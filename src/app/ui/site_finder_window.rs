//! Site Finder workbench: next-scan controls, live ranking, and retained evidence.
use super::{companion_guide, site_score};
use crate::app::RidgeCastApp;
use crate::engine::site_finder::SiteScanMode;
use crate::jobs::SiteFinderResult;

/// Mode name for a saved scan. The "gpu" backend string predates the mixed CPU+GPU Fast mode
/// and means a single-GPU scan, so it is labelled legacy instead of being mapped to `Fast`.
fn saved_scan_label(saved: &crate::engine::site_assumptions::SiteScanAssumptions) -> &'static str {
    if saved.backend == "gpu" {
        "Legacy fast (single GPU)"
    } else {
        saved
            .scan_mode()
            .map_or("Unknown mode", SiteScanMode::label)
    }
}

/// Why Fast mode cannot run with these settings, or `None` when it can. Fast uses one shared
/// approximation, so it is limited to legacy Longley-Rice with plain radios. This checks
/// compatibility only; it does not require an initialized GPU (Fast falls back to CPU).
pub(crate) fn fast_scan_unavailable_reason(
    propagation: &crate::engine::propagation::PropagationSettings,
    radio: &crate::engine::site_assumptions::SiteFinderRadioAssumptions,
    atmospheric_noise: bool,
) -> Option<String> {
    if !propagation.supports_gpu() {
        Some("Fast requires legacy Longley–Rice settings. Use Full quality for this model.".into())
    } else if !radio.supports_gpu() {
        Some("Use Full quality for surface height or measured antenna response.".into())
    } else if atmospheric_noise {
        Some("Use Full quality for atmospheric noise inputs.".into())
    } else {
        None
    }
}

/// Result of drawing the Full quality / Fast buttons: the mode clicked this frame, if any.
struct ScanModeActions {
    chosen: Option<SiteScanMode>,
    #[cfg(test)]
    rectangles: [egui::Rect; 2],
}

/// Draws the two scan-start buttons. Full quality needs only a free workbench and a search
/// area; Fast is additionally disabled when `fast_reason` is set, so a Fast restriction never
/// blocks Full quality. `estimates` are the per-button ETA captions, Full then Fast.
fn scan_mode_actions(
    ui: &mut egui::Ui,
    scan_blocker: Option<&str>,
    has_area: bool,
    fast_reason: Option<&str>,
    estimates: [&str; 2],
) -> ScanModeActions {
    let mut chosen = None;
    #[cfg(test)]
    let mut rectangles = [egui::Rect::NOTHING; 2];
    for (index, mode) in [SiteScanMode::FullQuality, SiteScanMode::Fast]
        .into_iter()
        .enumerate()
    {
        let fast = mode == SiteScanMode::Fast;
        let help = if let Some(reason) = scan_blocker {
            reason
        } else if !has_area {
            "Choose a search area on the map first."
        } else if fast {
            fast_reason.unwrap_or("Evaluate every candidate using the same approximation across CPU workers and available GPUs. CPU fallback keeps that approximation. Scores may differ from full ITM. A new scan replaces retained results; save them first.")
        } else {
            "Evaluate every candidate with the selected propagation model and captured settings, including full ITM. Uses parallel CPU workers. A new scan replaces retained results; save them first."
        };
        let mut button = egui::Button::new(format!("{} · {}", mode.label(), estimates[index]));
        if fast {
            button = button.fill(egui::Color32::from_rgb(34, 110, 77));
        }
        let response = ui
            .add_enabled(
                scan_blocker.is_none() && has_area && (!fast || fast_reason.is_none()),
                button,
            )
            .on_hover_text(help)
            .on_disabled_hover_text(help);
        #[cfg(test)]
        {
            rectangles[index] = response.rect;
        }
        if response.clicked() {
            chosen = Some(mode);
        }
    }
    ScanModeActions {
        chosen,
        #[cfg(test)]
        rectangles,
    }
}

/// A background bounds computation for legacy results that lack saved scan bounds. `epoch` and
/// `version` pin the document and scan it was started for; a reply for a stale pair is dropped.
pub(crate) struct FitRequest {
    epoch: u64,
    version: u64,
    receiver: std::sync::mpsc::Receiver<Option<(f64, f64, f64, f64)>>,
}

pub(crate) struct SiteFinderUiState {
    pub locked_bounds: Option<(f64, f64, f64, f64)>,
    pub results_tab: bool,
    pub show_raw: bool,
    pub shortlist_only: bool,
    pub shortlist: Vec<SiteFinderResult>,
    pub fit_rx: Option<FitRequest>,
    pub guide: companion_guide::CompanionGuide,
}

impl Default for SiteFinderUiState {
    fn default() -> Self {
        Self {
            locked_bounds: None,
            results_tab: false,
            show_raw: false,
            shortlist_only: false,
            shortlist: Vec::new(),
            fit_rx: None,
            guide: companion_guide::CompanionGuide::new(
                "site-finder-workbench",
                "site-finder-guide",
            ),
        }
    }
}

/// Whether a slider setting moved away from the value a scan recorded. The UI stores these as
/// `f32` and a saved scan as `f64`, so rounding noise alone must not raise the banner.
fn settings_differ(current: f64, saved: f64) -> bool {
    (current - saved).abs() > 1e-6 * saved.abs().max(1.0)
}

/// Identity of a candidate across re-rankings: exact lat/lon/tile-size bits, so pins and the
/// highlight survive live diversity changes (which alter scores but never positions).
pub(crate) fn candidate_key(site: &SiteFinderResult) -> [u64; 3] {
    [
        site.lat.to_bits(),
        site.lon.to_bits(),
        site.resolution_m.to_bits(),
    ]
}

/// The Site Finder window builder. Width is capped to the display so a narrow screen cannot
/// push the window's controls off-screen; the 390 pt minimum is the narrowest usable layout.
fn site_finder_window(context: &egui::Context) -> egui::Window<'static> {
    let style = context.global_style();
    let maximum_width = (context.content_rect().width()
        - egui::Frame::window(&style).total_margin().sum().x)
        .max(0.0);
    super::window_layout::fit_to_contents(
        egui::Window::new("Site Finder")
            .id(egui::Id::new("site-finder-workbench"))
            .collapsible(false)
            .default_width(840.0)
            .min_width(390.0_f32.min(maximum_width))
            .max_width(maximum_width),
        context,
    )
}

impl RidgeCastApp {
    /// Draws the Site Finder workbench and its companion guide on the UI thread. Scans, file
    /// dialogs, imports and exports run on workers and report back over channels. Persists
    /// settings when they change or the window closes, and re-ranks (in the background) when
    /// the diversity controls move.
    pub fn show_site_finder_window(&mut self, ui: &mut egui::Ui) {
        let context = ui.ctx().clone();
        if let Some(request) = &self.site_workbench.fit_rx
            && let Ok(bounds) = request.receiver.try_recv()
        {
            let current = request.epoch == self.network_document.epoch
                && request.version == self.site_finder_version;
            self.site_workbench.fit_rx = None;
            if current && let Some((w, s, e, n)) = bounds {
                self.fit_bounds(w, e, s, n);
            }
        }
        self.site_workbench.guide.sync(
            self.show_site_finder_window,
            self.site_finder_guide_auto_show,
        );
        let mut parent_rect = None;
        if self.show_site_finder_window {
            let mut open = true;
            let previous = self.site_finder_settings();
            let suppression = (self.site_finder_cluster_radius, self.site_finder_jealousy);
            let terrain = self.poll_site_finder_terrain_estimate(&context);
            let shown = site_finder_window(&context)
                .open(&mut open)
                .show(&context, |ui| {
                    ui.style_mut().wrap_mode=Some(egui::TextWrapMode::Wrap);
                    ui.horizontal_wrapped(|ui| {
                        ui.strong("Find promising transmitter locations");
                        let guide_button = ui.button("Guide").on_hover_text("Open Site Finder's Companion Guide. It explains the workflow and closes with this window.");
                        if guide_button.clicked() { self.site_workbench.guide.reopen(Some(guide_button.id)); }
                        ui.menu_button("Results…", |ui| { self.site_file_actions(ui); }).response.on_hover_text("Save or import a complete scan, export an image, or clear retained results.");
                    });
                    ui.separator();
                    // The footer's height is measured last frame (185 pt guess on the first) so the
                    // panes can be sized to leave it visible; on a very short window the whole
                    // body scrolls with the footer inline instead.
                    let footer_id=egui::Id::new("site-run-footer-height");
                    let footer_height=ui.data(|data|data.get_temp::<f32>(footer_id)).unwrap_or(185.0);
                    if ui.available_height() < footer_height+90.0 {
                        egui::ScrollArea::vertical().id_salt("site-small-window").min_scrolled_height(0.0).max_height(ui.available_height()).show(ui,|ui| {
                            ui.horizontal(|ui| {
                                ui.selectable_value(&mut self.site_workbench.results_tab,false,"Controls").on_hover_text("Choose search options and adjust live candidate diversity.");
                                ui.selectable_value(&mut self.site_workbench.results_tab,true,"Results").on_hover_text("Inspect retained candidates and their recorded score calculations.");
                            });
                            if self.site_workbench.results_tab {self.site_results_pane(ui);}else{self.site_controls_pane(ui);}
                            ui.separator();self.site_run_controls(ui,terrain.as_ref());
                        });
                        return;
                    }
                    // Reserve the measured run area before laying out the scrollable panes.
                    let body_height = (ui.available_height() - footer_height).max(0.0);
                    let narrow = ui.available_width() < 710.0;
                    if narrow {
                        ui.horizontal(|ui| {
                            ui.selectable_value(&mut self.site_workbench.results_tab, false, "Controls").on_hover_text("Choose the next search and adjust diversity on retained results.");
                            ui.selectable_value(&mut self.site_workbench.results_tab, true, "Results").on_hover_text("Inspect candidates, saved inputs and score calculations.");
                        });
                        egui::ScrollArea::vertical().id_salt("site-narrow-body").auto_shrink([false, true]).min_scrolled_height(0.0).max_height(body_height - 25.0).show(ui, |ui| {
                            if self.site_workbench.results_tab { self.site_results_pane(ui); } else { self.site_controls_pane(ui); }
                        });
                    } else {
                        let panes = ui.horizontal_top(|ui| {
                            ui.allocate_ui_with_layout(egui::vec2(330.0, body_height), egui::Layout::top_down(egui::Align::Min), |ui| {
                                egui::ScrollArea::vertical().id_salt("site-controls").auto_shrink([false, true]).min_scrolled_height(0.0).max_height(body_height).show(ui, |ui| { self.site_controls_pane(ui); });
                            });
                            let (_, divider) = ui.allocate_space(egui::vec2(ui.spacing().item_spacing.x, 0.0));
                            ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), body_height), egui::Layout::top_down(egui::Align::Min), |ui| {
                                egui::ScrollArea::vertical().id_salt("site-results").auto_shrink([false, true]).min_scrolled_height(0.0).max_height(body_height).show(ui, |ui| { self.site_results_pane(ui); });
                            });
                            divider.center().x
                        });
                        // A vertical Separator reserves all available height, including
                        // the footer's space. Paint only after the panes measure themselves.
                        ui.painter().vline(panes.inner, panes.response.rect.y_range(), ui.visuals().widgets.noninteractive.bg_stroke);
                    }
                    ui.separator();
                    let footer_start=ui.min_rect().bottom();
                    self.site_run_controls(ui, terrain.as_ref());
                    ui.data_mut(|data|data.insert_temp(footer_id,ui.min_rect().bottom()-footer_start+8.0));
                });
            parent_rect = shown.map(|shown| shown.response.rect);
            self.show_site_finder_window = open;
            if suppression != (self.site_finder_cluster_radius, self.site_finder_jealousy) {
                self.request_site_suppression(
                    self.site_finder_cluster_radius,
                    self.site_finder_jealousy,
                    &context,
                );
            }
            if previous != self.site_finder_settings() || !open {
                self.save_site_finder_settings();
            }
        }
        self.site_workbench.guide.sync(
            self.show_site_finder_window,
            self.site_finder_guide_auto_show,
        );
        let response = self.site_workbench.guide.show(
            &context,
            parent_rect,
            &companion_guide::SITE_FINDER_GUIDE,
            &mut self.site_finder_guide_auto_show,
        );
        if response.auto_show_changed {
            self.save_site_finder_settings();
        }
        if let Some(route) = response.documentation_route {
            // Resolve and open documentation on a worker, including existence checks.
            std::thread::spawn(move || {
                let executable = std::env::current_exe().ok();
                let workspace = std::env::current_dir().ok();
                if let Some((directory, workspace)) = executable
                    .as_ref()
                    .and_then(|path| path.parent())
                    .zip(workspace.as_deref())
                {
                    match crate::app::file_commands::find_documentation(directory, workspace, route)
                    {
                        Ok(path) => {
                            let _ = super::open_path::open_file(&path);
                        }
                        Err(error) => eprintln!("{error}"),
                    }
                }
            });
        }
    }

    /// Next-scan controls and live diversity. Everything except the diversity group affects only
    /// the next scan; diversity re-ranks retained results from their raw scores.
    fn site_controls_pane(&mut self, ui: &mut egui::Ui) {
        ui.strong("Search area");
        let bounds = self.site_workbench.locked_bounds.or(self.visible_bounds);
        ui.small(if self.site_workbench.locked_bounds.is_some() {
            "Locked area · retained while you inspect the map"
        } else {
            "Current map view · captured when a scan starts"
        });
        ui.horizontal(|ui| {
            let mut locked = self.site_workbench.locked_bounds.is_some();
            if ui.add_enabled(bounds.is_some(), egui::Checkbox::new(&mut locked, "Lock current area")).on_hover_text("Keep this view's geographic bounds for the next scan while panning to inspect candidates. Unlock to follow the map again.").on_disabled_hover_text("The map area is not available yet.").changed() {
                self.site_workbench.locked_bounds = if locked { bounds } else { None };
            }
            if ui.add_enabled(bounds.is_some(), egui::Button::new("Show boundary")).on_hover_text("Fit the map to the next scan's area. Lock it first to keep that area while inspecting sites.").on_disabled_hover_text("The map area is not available yet.").clicked() && let Some((w,s,e,n)) = bounds { self.fit_bounds(w,e,s,n); }
        });
        ui.checkbox(&mut self.site_finder_exclude_fully_water, "Exclude fully water tiles").on_hover_text("Skip a tile when its whole footprint is confirmed water. RidgeCast checks cached regional water polygons first and falls back to cached land cover when the regional result is unknown. Mixed shoreline and island tiles and areas that remain unknown stay eligible. This setting controls repeater placement. Water coverage value is a separate setting. Clear the checkbox to consider offshore sites.");
        ui.separator();
        ui.strong("Next scan");
        ui.horizontal_wrapped(|ui| {
            ui.label("Quality");
            for (label, radius, refinement, clutter) in [("Fast",200.0,0,false),("Balanced",100.0,1,true),("Detailed",30.0,2,true)] {
                let selected = self.site_finder_resolution_m == radius && self.site_finder_recursion == refinement && self.site_finder_use_land_cover == clutter;
                if ui.selectable_label(selected,label).on_hover_text(format!("Set tile radius to {}, refinement depth to {refinement}, and clutter to {clutter}. Radios, score objective and live diversity stay as chosen.", self.unit_system.height(radius))).clicked() {
                    self.site_finder_resolution_m = radius; self.site_finder_recursion = refinement; self.site_finder_use_land_cover = clutter; self.site_finder_show_resolution_preview = true;
                }
            }
        });
        let size = crate::app::units::height_slider(
            ui,
            self.unit_system,
            &mut self.site_finder_resolution_m,
            1.0..=500.0,
            "Scan tile radius",
            1.0,
            "Center-to-corner radius of each candidate hex. Halving it creates about four times as many candidates. The numeric value can be entered exactly; a map example shows its size. Changing this affects the next scan, not retained results.",
        );
        if size.changed() {
            self.site_finder_show_resolution_preview = true;
        }
        ui.small(format!(
            "Neighbor center spacing ≈ {}",
            self.unit_system
                .height(self.site_finder_resolution_m * 3.0_f64.sqrt())
        ));
        let old_objective = self.site_finder_grade_by_population;
        egui::ComboBox::from_id_salt("site-objective").selected_text(if old_objective { "Population" } else { "Geographic coverage" }).show_ui(ui, |ui| {
            ui.selectable_value(&mut self.site_finder_grade_by_population,false,"Geographic coverage").on_hover_text("Rank sites by sums of grade contributions: good 1, fair 0.5, marginal 0.1, unserved −0.1, with water/shore weighting.");
            ui.selectable_value(&mut self.site_finder_grade_by_population,true,"Population").on_hover_text("Rank sites by area-weighted WorldPop density in covered ray sectors, plus a small geographic tie-breaker. Scores are not counts of distinct people served.");
        }).response.on_hover_text("Choose what the next scan should reward. Retained scores keep their original objective.");
        if old_objective != self.site_finder_grade_by_population
            && self.site_finder_grade_by_population
            && let Some(area) = bounds
        {
            let required = crate::app::site_finder_population::evaluation_bounds(
                area,
                None,
                self.coverage_range_m,
            );
            if let Some(country) =
                crate::engine::population::country_codes_for_bounds(&required).first()
            {
                self.site_finder_population_ui.set_country(country);
            }
        }
        if self.site_finder_grade_by_population {
            let area = bounds.map(|area| {
                crate::app::site_finder_population::evaluation_bounds(
                    area,
                    None,
                    self.coverage_range_m,
                )
            });
            self.site_finder_population_ui
                .show(ui, &self.population_manager, area);
        }
        self.show_site_finder_existing_coverage_controls(ui);
        ui.separator();
        ui.group(|ui| {
            ui.horizontal(|ui| { ui.strong("Candidate diversity"); ui.colored_label(egui::Color32::from_rgb(80,185,125),"Updates live"); });
            let retained_radius = self.site_finder_completed_assumptions.as_ref().or(self.site_finder_scan_assumptions.as_ref()).map_or(self.site_finder_resolution_m,|snapshot|snapshot.resolution_m);
            ui.add(crate::app::ui::slider(&mut self.site_finder_cluster_radius,0..=32).text("Neighborhood · hex steps")).on_hover_text("Compare sites within this many map cells at the same scan resolution. Weaker neighbors move down the ranking. Zero turns this off.");
            ui.small(format!("≈ {} on {} grid", self.unit_system.height(self.site_finder_cluster_radius as f64 * 3.0_f64.sqrt() * retained_radius), if self.site_finder_results.is_empty() { "next scan" } else { "retained scan" }));
            ui.add_enabled(self.site_finder_cluster_radius>0,crate::app::ui::slider(&mut self.site_finder_jealousy,0.0..=1.0).step_by(0.01).text("Jealousy")).on_hover_text("Raise this to push weaker sites farther down when a better site is nearby, even if their scores are close. Changes the ranking without recalculating coverage.").on_disabled_hover_text("Set Neighborhood above zero to compare nearby sites.");
            ui.horizontal_wrapped(|ui| {
                if ui.button("Gentler").on_hover_text("Lower Jealousy by 0.1 so weaker sites near a better site move down less.").clicked() { self.site_finder_jealousy = (self.site_finder_jealousy-0.1).max(0.0); }
                if ui.button("Stronger").on_hover_text("Raise Jealousy by 0.1 so weaker sites near a better site move down more.").clicked() { self.site_finder_jealousy = (self.site_finder_jealousy+0.1).min(1.0); }
                if ui.add_enabled(self.site_finder_completed_assumptions.is_some(),egui::Button::new("Restore scan values")).on_hover_text("Restore the radius and jealousy saved with this scan, then recompute display scores from its raw scores.").on_disabled_hover_text("Load or complete a scan with recorded inputs to restore its diversity settings.").clicked() && let Some(snapshot)=&self.site_finder_completed_assumptions {
                    self.site_finder_cluster_radius=snapshot.cluster_radius;self.site_finder_jealousy=snapshot.cluster_jealousy;
                }
            });
            if self.site_finder_suppression_work.is_busy() { ui.small("Updating ranking…"); }
            if self.site_finder_start_time.is_some() { ui.small("Live changes apply when this scan finishes."); }
        });
        ui.separator();
        ui.strong("Comparison baseline");
        ui.small(format!(
            "TX {} → RX {}",
            self.site_finder_radio.transmitter.name, self.site_finder_radio.receiver.name
        ));
        ui.small(format!(
            "{} MHz · {} range · {}",
            self.mesh.frequency_mhz,
            self.unit_system.distance(self.coverage_range_m),
            self.propagation_settings.model.label()
        ));
        ui.small("Keep radios fixed when comparing scans; tile size, objective and data also affect scores.");
        if ui.link("Coverage's test radio is separate").on_hover_text("Highlight the ordinary Coverage test-radio assumptions in the workbench. Editing that test radio does not change this scan's reference receiver.").clicked() {self.flash_test_node_until=Some(std::time::Instant::now()+std::time::Duration::from_millis(1500));}
        self.site_radio_ui(ui);
        let old_node_scoring = (
            self.site_finder_factor_in_ambient_noise,
            self.site_finder_water_weight,
            self.site_finder_coastline_attenuation,
            self.site_finder_water_coastline_distance_km,
        );
        ui.collapsing("Advanced scan options", |ui| {
            ui.add(crate::app::ui::slider(&mut self.site_finder_recursion,0..=5).text("Refinement depth")).on_hover_text("After each completed scan, refine its top ten diversity-adjusted candidates into seven half-radius children each. Overlapping children are deduplicated; retained coarse results remain visible. Each level adds at most about 70 candidates.");
            ui.checkbox(&mut self.site_finder_use_land_cover,"Land-cover clutter").on_hover_text("Include trees/buildings in path profiles and endpoint canopy attenuation. Unknown classification can make ray samples unavailable; acquiring missing data adds time.");
            ui.checkbox(&mut self.site_finder_factor_in_ambient_noise,"Environmental noise").on_hover_text("Raise the selected receiver's scoring floor by modeled environmental noise at the candidate; requested atmospheric noise is evaluated at each receiving sample. Uses land cover/population and receiver noise figure and bandwidth; these are model estimates, not noise measurements.");
            egui::ComboBox::from_label("Candidate placement").selected_text(self.site_finder_sample_mode.label()).show_ui(ui, |ui| {
                for mode in crate::engine::site_finder::SiteSampleMode::ALL { ui.selectable_value(&mut self.site_finder_sample_mode,mode,mode.label()).on_hover_text(match mode {
                    crate::engine::site_finder::SiteSampleMode::HexCenter=>"Place the test transmitter at the cell center using its ground elevation.",
                    crate::engine::site_finder::SiteSampleMode::HexAverage=>"Place it at the cell center using average sampled ground elevation; this is a virtual model origin.",
                    crate::engine::site_finder::SiteSampleMode::HexHighest=>"Place it at the highest sampled ground point in the cell.",
                    crate::engine::site_finder::SiteSampleMode::HexHighestLandCover=>"Place it atop the highest sampled ground plus clutter; inspect and validate the saved canopy origin before creating a node.",
                }); }
            }).response.on_hover_text("Choose the position/elevation used for each hypothetical candidate transmitter. Saved results retain the actual evaluated origin.");
            ui.add(crate::app::ui::slider(&mut self.site_finder_water_weight,0.0..=1.0).step_by(0.01).text("Water coverage value").custom_formatter(|n,_|format!("{:.0}%",n*100.0))).on_hover_text("Geographic value of successful coverage over deep water relative to land. Independent of excluding water candidate locations. Unserved samples still cost −0.1; population uses this in its geographic tie-breaker.");
            ui.checkbox(&mut self.site_finder_coastline_attenuation,"Shoreline weighting").on_hover_text("Successful nearshore water samples keep more value, decreasing exponentially toward the water-value floor with distance to land along the sampled ray.");
            if self.site_finder_coastline_attenuation {
                let mut meters=f64::from(self.site_finder_water_coastline_distance_km)*1000.0;
                if crate::app::units::distance_slider(ui,self.unit_system,&mut meters,100.0..=50_000.0,"Shore falloff distance","At this distance from sampled land, about 37% of water value above the deep-water floor remains. Changing it affects the next scan.").changed() { self.site_finder_water_coastline_distance_km=(meters/1000.0) as f32; }
            }
            if ui.button("Reset search options").on_hover_text("Restore tile size, refinement, objective, water eligibility, clutter, noise, placement and coverage exclusion. Preserve radios, live diversity and appearance.").clicked() {
                let d=crate::config::SiteFinderSettings::default();self.site_finder_resolution_m=d.resolution_m;self.site_finder_recursion=d.recursion;self.site_finder_grade_by_population=d.grade_by_population;self.site_finder_exclude_fully_water=d.exclude_fully_water;self.site_finder_use_land_cover=d.use_land_cover;self.site_finder_factor_in_ambient_noise=d.factor_in_ambient_noise;self.site_finder_sample_mode=d.sample_mode;self.site_finder_water_weight=d.water_weight;self.site_finder_coastline_attenuation=d.coastline_attenuation;self.site_finder_water_coastline_distance_km=d.water_coastline_distance_km;self.site_finder_skip_existing_coverage=d.skip_existing_coverage;self.site_finder_existing_coverage_threshold=d.existing_coverage_threshold;self.site_finder_show_resolution_preview=true;
            }
        }).header_response.on_hover_text("Less frequent next-scan controls: refinement, terrain/clutter, noise, placement and water/shore weighting.");
        if old_node_scoring
            != (
                self.site_finder_factor_in_ambient_noise,
                self.site_finder_water_weight,
                self.site_finder_coastline_attenuation,
                self.site_finder_water_coastline_distance_km,
            )
        {
            self.clear_node_site_scores();
        }
    }

    /// Ranked candidate table plus the saved-inputs summary. Scores shown come from the retained
    /// scan's frozen assumptions, not from the current controls; a banner flags when they differ.
    fn site_results_pane(&mut self, ui: &mut egui::Ui) {
        let total = self.site_finder_results.len() + self.site_finder_overlay_results.len();
        ui.strong(format!("Candidates · {total} retained"));
        ui.small(&self.site_finder_status);
        let snapshot = self
            .site_finder_completed_assumptions
            .clone()
            .or(self.site_finder_scan_assumptions.clone());
        if total > 0 {
            if let Some(saved) = &snapshot {
                ui.collapsing("Saved scan inputs",|ui| {
                    ui.small(format!("TX {} → RX {} · {:.1} kHz",saved.radio.transmitter.name,saved.radio.receiver.name,saved.radio.receiver.noise_equivalent_bandwidth_hz/1000.0));
                    ui.small(format!("{} MHz · {} range · {} tiles · {} · {:?}",saved.frequency_mhz,self.unit_system.distance(saved.range_m),self.unit_system.height(saved.resolution_m),saved_scan_label(saved),saved.sampling));
                    ui.small(format!("Objective: {}; thresholds {:.1}/{:.1}/{:.1} dB; clutter {}; noise {}; exclude water {}.",if saved.grade_by_population {"Population"}else{"Geographic"},saved.thresholds_db[0],saved.thresholds_db[1],saved.thresholds_db[2],saved.use_land_cover_clutter,saved.factor_in_noise,saved.exclude_fully_water));
                    ui.small(&saved.data_availability);
                }).header_response.on_hover_text("Immutable inputs used for these retained results. Editing controls changes the next scan; diversity and appearance update this scan live.");
                if self.site_finder_radio != saved.radio
                    || self.site_finder_resolution_m != saved.resolution_m
                    || self.coverage_range_m != saved.range_m
                    || self.mesh.frequency_mhz != saved.frequency_mhz
                    || self.propagation_settings != saved.propagation
                    || self.site_finder_grade_by_population != saved.grade_by_population
                    || self.site_finder_use_land_cover != saved.use_land_cover_clutter
                    || self.site_finder_factor_in_ambient_noise != saved.factor_in_noise
                    || self.site_finder_sample_mode != saved.sampling
                    || settings_differ(self.site_finder_water_weight as f64, saved.water_weight)
                    || self.site_finder_coastline_attenuation != saved.coastline_attenuation
                    || settings_differ(
                        self.site_finder_water_coastline_distance_km as f64 * 1000.0,
                        saved.coastline_falloff_m,
                    )
                    || self.site_finder_exclude_fully_water != saved.exclude_fully_water
                    || self.site_finder_recursion != saved.refinement_depth
                    || self.site_finder_coverage_cutoff() != saved.coverage_cutoff_db
                    || self.mesh.config.ambient_noise != saved.ambient_noise
                    || [
                        self.mesh.config.snr_color_good,
                        self.mesh.config.snr_color_fair,
                        self.mesh.config.snr_color_marginal,
                    ] != saved.thresholds_db
                {
                    ui.colored_label(egui::Color32::from_rgb(225,170,65),"Next-scan settings differ from these saved results.").on_hover_text("The candidates and score tooltips still use the saved scan. Start another scan to evaluate pending radio/search changes.");
                }
            } else {
                ui.small("Legacy import · original scan inputs unknown");
            }
        }
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.site_workbench.show_raw,"Raw score").on_hover_text("Show each candidate's score before live diversity reduces it. Hover either score for the recorded calculation.");
            ui.checkbox(&mut self.site_workbench.shortlist_only,"Shortlist").on_hover_text("Show only candidates you pinned with the star action; pins last for this retained scan.");
            if ui.add_enabled(total>0 && self.site_finder_start_time.is_none() && self.site_workbench.fit_rx.is_none(),egui::Button::new("Fit results")).on_hover_text("Fit the map to the saved scan area. For legacy results, calculate candidate bounds on a background worker.").on_disabled_hover_text("Complete or stop the scan and wait for any previous fit request. Retained candidates are required.").clicked() {
                if let Some(saved)=&snapshot { let(w,s,e,n)=saved.bounds;self.fit_bounds(w,e,s,n); }
                else {
                    let base=self.site_finder_results.clone();let overlays=self.site_finder_overlay_results.clone();let context=ui.ctx().clone();
                    let(sender,receiver)=std::sync::mpsc::channel();self.site_workbench.fit_rx=Some(FitRequest { epoch:self.network_document.epoch,version:self.site_finder_version,receiver });
                    std::thread::spawn(move || {
                        let mut bounds=None;
                        for site in base.iter().chain(overlays.iter()) {bounds=Some(bounds.map_or((site.lon,site.lat,site.lon,site.lat),|(w,s,e,n):(f64,f64,f64,f64)|(w.min(site.lon),s.min(site.lat),e.max(site.lon),n.max(site.lat))));}
                        drop(base);drop(overlays);let _=sender.send(bounds);context.request_repaint();
                    });
                }
            }
            ui.menu_button("Appearance",|ui| {
                let opacity=self.site_finder_opacity;let blend=self.site_finder_blend_mode;
                ui.add(crate::app::ui::slider(&mut self.site_finder_opacity,0.0..=1.0).text("Overlay opacity")).on_hover_text("Change heatmap transparency. This affects appearance only.");
                for mode in [crate::display::OverlayBlendMode::Normal,crate::display::OverlayBlendMode::Multiply] { ui.selectable_value(&mut self.site_finder_blend_mode,mode,mode.label()).on_hover_text("Normal alpha blends the heatmap; Multiply preserves more map texture. Neither changes candidate scores."); }
                if opacity!=self.site_finder_opacity || blend!=self.site_finder_blend_mode { self.site_finder_raster=None;self.site_finder_raster_multiply_pixels=None;self.site_finder_vector_cache=None;self.site_finder_render_revision=self.site_finder_render_revision.wrapping_add(1); }
            }).response.on_hover_text("Change the result overlay's opacity and blend mode.");
        });
        if ui.button("Adjust diversity").on_hover_text("Open the controls for spreading high-ranked candidates across the map. Uses the results from this scan.").clicked() { self.site_workbench.results_tab=false; }
        if total == 0 {
            ui.add_space(20.0);
            ui.label("Choose the area and search options, then choose Full quality or Fast.");
            return;
        }
        ui.small("Diversity-adjusted score · hover for math and frozen inputs");
        let ranked = self.site_finder_top_sites.frame(
            self.site_finder_results_revision,
            &self.site_finder_results,
            &self.site_finder_overlay_results,
            || crate::app::repaint_wake(ui.ctx()),
        );
        let rows: Vec<_> = if self.site_workbench.shortlist_only {
            self.site_workbench.shortlist.clone()
        } else {
            ranked
                .as_ref()
                .map(|rows| rows.to_vec())
                .unwrap_or_default()
        };
        if ranked.is_none() && !self.site_workbench.shortlist_only {
            ui.small("Ranking candidates…");
        }
        let compact = ui.available_width() < 430.0;
        egui::Grid::new("site-candidate-table").striped(true).spacing(egui::vec2(8.0,6.0)).show(ui,|ui| {
            ui.strong("Pin");ui.strong("Site");ui.strong("Adjusted");if self.site_workbench.show_raw {ui.strong("Raw");}ui.end_row();
            for (index,site) in rows.iter().enumerate() {
                let key=candidate_key(site);let pinned=self.site_workbench.shortlist.iter().any(|row|candidate_key(row)==key);
                if ui.button(if pinned {"★"}else{"☆"}).on_hover_text(if pinned {"Remove this candidate from the shortlist."}else{"Pin this candidate to the shortlist for this retained scan."}).clicked() {
                    if pinned {self.site_workbench.shortlist.retain(|row|candidate_key(row)!=key);}else{self.site_workbench.shortlist.push(site.clone());}
                    if self.site_finder_suppression_work.is_busy() {self.request_site_suppression(self.site_finder_cluster_radius,self.site_finder_jealousy,ui.ctx());}
                }
                let(lat,lon)=crate::app::site_rankings::candidate_position(site);
                let selected=self.highlighted_site.as_ref().is_some_and(|row|candidate_key(row)==key);
                if ui.selectable_label(selected,if compact {format!("#{}  {:.4}\n       {:.4}",index+1,lat,lon)}else{format!("#{}  {:.4}, {:.4}",index+1,lat,lon)}).on_hover_text("Select this candidate, highlight its tile, and center the map on its evaluated transmitter origin. Selection survives live ranking changes.").clicked() {
                    self.highlighted_site=Some(site.clone());self.map_manager.memory.center_at(walkers::Position::new(lon,lat));
                    if self.site_finder_suppression_work.is_busy() {self.request_site_suppression(self.site_finder_cluster_radius,self.site_finder_jealousy,ui.ctx());}
                }
                ui.label(egui::RichText::new(format!("{:.1}",site.score)).monospace()).on_hover_ui(|ui|site_score::show(ui,site,snapshot.as_deref()));
                if self.site_workbench.show_raw {ui.label(format!("{:.1}",site.base_score)).on_hover_ui(|ui|site_score::show(ui,site,snapshot.as_deref()));}ui.end_row();
            }
        });
        ui.separator();
        self.site_candidate_export_ui(ui);
        if let Some(site) = self.highlighted_site.clone() {
            ui.separator();
            ui.strong("Selected candidate");
            ui.label(format!(
                "Raw {:.2} · adjusted {:.2}",
                site.base_score, site.score
            ))
            .on_hover_ui(|ui| site_score::show(ui, &site, snapshot.as_deref()));
            ui.collapsing("Score details (full calculation)", |ui| {
                site_score::show(ui, &site, snapshot.as_deref());
            }).header_response.on_hover_text("Keep the full score math and frozen inputs open in this scrollable results pane. Useful when a hover explanation is too tall for the screen.");
            self.site_origin_controls(ui, site.clone());
            let refine_blocker = self.site_finder_refinement_blocker();
            if ui
                .add_enabled(refine_blocker.is_none(), egui::Button::new("Refine using saved inputs"))
                .on_hover_text("Scan seven half-radius children with the saved radios, model, objective and data. Keep the existing grid and its scores.")
                .on_disabled_hover_text(refine_blocker.unwrap_or_default())
                .clicked()
            {
                self.start_site_refinement(ui.ctx(),site);
            }
        }
    }

    /// The footer: candidate-count estimate, terrain readiness, scan start/stop buttons and
    /// export progress. Buttons are disabled while any scan, coverage run, benchmark, import or
    /// export is active so they never compete for workers or the cache.
    fn site_run_controls(
        &mut self,
        ui: &mut egui::Ui,
        terrain: Option<&crate::engine::terrain::TerrainRequestEstimate>,
    ) {
        let area = self.site_workbench.locked_bounds.or(self.visible_bounds);
        let candidates = area
            .map(|(w, s, e, n)| {
                // Global-grid cells are projected using these fixed scales. Area is divided by
                // a regular hexagon's area (1.5*sqrt(3)*r^2, r = center-to-corner radius). Each
                // refinement level adds at most ~70 candidates (top 10 x 7 children).
                let square_m = ((e - w)
                    * (n - s)
                    * crate::engine::site_finder::GRID_LAT_M_PER_DEG
                    * crate::engine::site_finder::GRID_LON_M_PER_DEG)
                    .max(0.0);
                square_m / (1.5 * 3.0_f64.sqrt() * self.site_finder_resolution_m.powi(2))
                    + self.site_finder_recursion as f64 * 70.0
            })
            .unwrap_or(0.0);
        ui.horizontal_wrapped(|ui| {
            ui.small(format!("≈ {:.0} candidates before water eligibility",candidates));
            if ui.button("Benchmark this computer…").on_hover_text("Open the application-wide CPU/GPU benchmark. Its calibration is shared with Coverage and survives closing Site Finder and restarting RidgeCast.").clicked() {self.show_performance_window=true;}
        });
        if let Some(terrain) = terrain {
            ui.small(if terrain.total_tiles() > 0 {
                terrain.site_finder_message()
            } else {
                "Terrain is cached · data preparation can still add time".into()
            });
        } else {
            ui.small("Checking terrain readiness…");
        }
        let scanning = self.site_finder_start_time.is_some();
        let scan_blocker = self.site_finder_scan_blocker();
        let fast_reason = fast_scan_unavailable_reason(
            &self.propagation_settings,
            &self.site_finder_radio,
            self.site_finder_factor_in_ambient_noise
                && self.mesh.config.ambient_noise.atmospheric.is_some(),
        );
        let full_eta = self.site_eta_label(candidates);
        ui.horizontal_wrapped(|ui| {
            if let Some(mode) = scan_mode_actions(ui, scan_blocker, area.is_some(), fast_reason.as_deref(), [full_eta.as_str(), "not calibrated"]).chosen {
                self.site_finder_current_recursion = 0;
                self.start_site_finder(ui.ctx(), mode, None, None);
            }
            if ui.add_enabled(scanning,egui::Button::new("Stop and keep results")).on_hover_text("Cancel the active scan and retain all candidates already received. Live diversity then updates these partial results.").on_disabled_hover_text("No Site Finder scan is running.").clicked() {self.stop_site_scan(ui.ctx());}
        });
        ui.small("Full quality keeps the selected CPU model. Fast shares an approximation across CPU workers and available GPUs.");
        if let Some(reason) = fast_reason {
            ui.small(format!("Fast unavailable: {reason}"));
        }
        if (!self.site_finder_results.is_empty() || !self.site_finder_overlay_results.is_empty())
            && !scanning
        {
            ui.small(
                "Starting a new scan replaces these results. Save the scan from Results… first.",
            );
        }
        if scanning {
            ui.add(
                egui::ProgressBar::new(self.site_finder_progress)
                    .show_percentage()
                    .text(format!(
                        "{} · {}",
                        self.site_finder_scan_assumptions
                            .as_deref()
                            .map_or("Unknown mode", saved_scan_label),
                        self.site_finder_status
                    )),
            );
        }
        if self.site_finder_export_rx.is_some() {
            ui.horizontal_wrapped(|ui| {
                ui.spinner(); ui.label("Result export is running…");
                if ui.button("Cancel export").on_hover_text("Cancel the active result export. The existing destination file is preserved until a successful replacement is ready.").clicked() { self.site_finder_export_control.cancel(); }
            });
        }
        if let Some(status) = &self.site_finder_export_status {
            ui.small(status);
        }
    }

    /// Duration caption for a Full quality scan of about `candidates` tiles. Uses the benchmark
    /// calibration when this workload has one, otherwise a generic guess.
    fn site_eta_label(&self, candidates: f64) -> String {
        let compatible = !self.site_finder_use_land_cover
            && !self.site_finder_grade_by_population
            && !self.site_finder_factor_in_ambient_noise
            && self.site_finder_sample_mode
                == crate::engine::site_finder::SiteSampleMode::HexCenter
            && self.site_finder_radio.supports_gpu();
        let request = crate::performance::SiteEstimateRequest {
            backend: crate::performance::Backend::Cpu,
            candidates: candidates.ceil() as u64,
            range_m: self.coverage_range_m,
            propagation: &self.propagation_settings,
            compatible_features: compatible,
            gpu_identity: self.gpu_engine.as_ref().map(|engine| engine.identity()),
        };
        if let Some(estimate) = self.performance.estimate_site(request) {
            return format!(
                "{}–{} · {}",
                crate::coverage_eta::format_coverage_eta(estimate.lower_seconds),
                crate::coverage_eta::format_coverage_eta(estimate.upper_seconds),
                if estimate.calibrated {
                    "benchmark"
                } else {
                    "rough baseline"
                }
            );
        }
        // Coarse warm-terrain estimate until this workload has calibration: an assumed 0.8
        // candidates/s per worker (workers capped at 8) at 10 km range, scaled linearly by range
        // (floored at 1 km) and doubled with clutter. Not measured; labelled "generic".
        let workers = std::thread::available_parallelism().map_or(1, |count| count.get().min(8));
        let rate = workers as f64 * 0.8;
        let factor = if self.site_finder_use_land_cover {
            2.0
        } else {
            1.0
        };
        let seconds = candidates / rate * (self.coverage_range_m / 10_000.0).max(0.1) * factor;
        format!(
            "{} · generic",
            crate::coverage_eta::format_coverage_eta(seconds)
        )
    }

    /// Cancels the running scan but keeps what it already delivered. Bumping the version is the
    /// cancellation signal: workers compare it with the shared counter, and the fresh channel
    /// drops any results still in flight from the old scan.
    fn stop_site_scan(&mut self, context: &egui::Context) {
        self.site_finder_version = self.site_finder_version.wrapping_add(1);
        self.site_finder_cancel_flag.store(
            self.site_finder_version,
            std::sync::atomic::Ordering::SeqCst,
        );
        (self.site_finder_tx, self.site_finder_rx) = crate::site_results::latest_channel();
        self.site_finder_start_time = None;
        self.site_finder_status = "Stopped · partial results retained".into();
        if let Some(mut assumptions) = self.site_finder_scan_assumptions.clone() {
            std::sync::Arc::make_mut(&mut assumptions)
                .data_availability
                .push_str(" Scan stopped; retained candidates are a partial evaluation.");
            self.site_finder_completed_assumptions = Some(assumptions);
        }
        self.request_site_suppression(
            self.site_finder_cluster_radius,
            self.site_finder_jealousy,
            context,
        );
        self.site_finder_raster = None;
        self.site_finder_vector_cache = None;
        self.site_finder_render_revision = self.site_finder_render_revision.wrapping_add(1);
    }
}

impl RidgeCastApp {
    /// Controls for excluding already-covered samples from scoring. Returns true when the toggle
    /// or threshold changed. Only reads the coverage currently on the map; it does not compute any.
    fn show_site_finder_existing_coverage_controls(&mut self, ui: &mut egui::Ui) -> bool {
        use crate::engine::site_finder::ExistingCoverageThreshold;

        let mut changed = ui
            .checkbox(
                &mut self.site_finder_skip_existing_coverage,
                "Skip Existing Coverage",
            )
            .on_hover_text(
                "Ignore every sample point the coverage currently on the map already serves at or \
                 above the chosen level, so scans rank candidate sites by the coverage they would \
                 add rather than their raw reach. A commanding site inside your existing footprint \
                 then scores near zero. Calculate coverage for the nodes you already have first. \
                 Applies to scans started after the change.",
            )
            .changed();
        if !self.site_finder_skip_existing_coverage {
            return changed;
        }

        let config = &self.mesh.config;
        let threshold_text = |threshold: ExistingCoverageThreshold| {
            format!(
                "{} (≥ {:.0} dB)",
                threshold.label(),
                threshold.cutoff_db(
                    config.snr_color_good,
                    config.snr_color_fair,
                    config.snr_color_marginal,
                ),
            )
        };
        let previous = self.site_finder_existing_coverage_threshold;
        egui::ComboBox::from_label("Already Served At")
            .selected_text(threshold_text(previous))
            .show_ui(ui, |ui| {
                for threshold in ExistingCoverageThreshold::ALL {
                    let tooltip = match threshold {
                        ExistingCoverageThreshold::Marginal => {
                            "Skip anything the network reaches at all. Candidates are ranked \
                             purely by new ground."
                        }
                        ExistingCoverageThreshold::Fair => {
                            "Skip ground already served at Fair or Good. Candidates also get \
                             credit for shoring up Marginal areas."
                        }
                        ExistingCoverageThreshold::Good => {
                            "Skip only ground already served at Good. Candidates also get credit \
                             for strengthening Fair and Marginal areas."
                        }
                    };
                    ui.selectable_value(
                        &mut self.site_finder_existing_coverage_threshold,
                        threshold,
                        threshold_text(threshold),
                    )
                    .on_disabled_hover_text(tooltip)
                    .on_hover_text(tooltip);
                }
            })
            .response
            .on_hover_text(
                "The coverage-map color band at which a point counts as already served. The dB \
                 values follow the network's SNR color thresholds.",
            );
        changed |= previous != self.site_finder_existing_coverage_threshold;

        let note = if self.is_calculating_coverage {
            "A filtered scan waits for the active RF coverage calculation to finish.".to_string()
        } else if let Some(source) = self.current_full_coverage() {
            let cells = self.coverage_filter_points.len();
            format!(
                "Filtering from RF coverage run {} ({}), using {cells} usable cells. The input stays tied to RF coverage when you change overlays.",
                source.version,
                source.scope(),
            )
        } else {
            "A filtered scan needs completed, current RF coverage. Calculate coverage or turn off Skip existing coverage to scan.".to_string()
        };
        ui.label(egui::RichText::new(note).small().weak());
        changed
    }

    /// The Results menu: JSON export/import, image export and clear. File dialogs and all I/O
    /// run on spawned threads; clear also bumps the scan version to orphan in-flight results.
    fn site_file_actions(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
                        let has_results = !self.site_finder_results.is_empty()
                            || !self.site_finder_overlay_results.is_empty();
                        let export_btn = ui.add_enabled(has_results && self.site_finder_start_time.is_none() && !self.site_finder_suppression_work.is_busy() && self.site_finder_export_rx.is_none(), egui::Button::new("Export JSON..."))
                            .on_hover_text("Saves the full result set (base grid + recursion overlays, raw scores included) so a long scan can be reloaded later.").on_disabled_hover_text("Retain candidates and finish the active scan, live ranking and any export first.");
                        if export_btn.clicked() {
                            let export = crate::app::site_export::SiteFinderExport { version: 2, resolution_m: self.site_finder_completed_assumptions.as_ref().map_or(self.site_finder_scan_resolution_m.max(1.0), |snapshot| snapshot.resolution_m), results: self.site_finder_results.clone(), overlay_results: self.site_finder_overlay_results.clone(), assumptions: self.site_finder_completed_assumptions.as_deref().cloned(), display_suppression: self.site_finder_display_suppression };
                            self.site_finder_export_control = Default::default(); let control = self.site_finder_export_control.clone();
                            let (tx,rx) = std::sync::mpsc::channel(); self.site_finder_export_rx = Some(rx); let ctx = ui.ctx().clone();
                            std::thread::spawn(move || {
                                let status = if let Some(path) = rfd::FileDialog::new().add_filter("JSON", &["json"]).set_file_name("site_finder_results.json").save_file() {
                                    match export.save_cancellable(&path,&control) { Ok(()) => format!("Exported results to {}",path.display()), Err(error) => format!("Export failed: {error}") }
                                } else { "Export canceled.".into() };
                                let _ = tx.send(status);ctx.request_repaint();
                            });
                        }
                        let import_btn = ui.add_enabled(self.site_finder_start_time.is_none() && self.site_finder_import_rx.is_none() && self.site_finder_export_rx.is_none(), egui::Button::new("Import JSON..."))
                            .on_hover_text("Loads retained results and original scan inputs without changing network settings. Adjust Neighborhood and Jealousy to update scores automatically; Restore scan values restores the original diversity.").on_disabled_hover_text("Finish or cancel the active scan or result operation before importing another scan.");
                        if import_btn.clicked() {
                            let (tx,rx) = std::sync::mpsc::channel();self.site_finder_import_rx = Some(rx); let ctx = ui.ctx().clone();
                            self.site_finder_import_epoch = self.network_document.epoch;
                            std::thread::spawn(move || {
                                let result = if let Some(path) = rfd::FileDialog::new().add_filter("JSON", &["json"]).pick_file() {
                                    crate::app::site_export::load_results_json(&path).map(|export| (path,export)).map_err(|error|error.to_string())
                                } else { Err("Import canceled.".into()) };
                                let _=tx.send(result);ctx.request_repaint();
                            });
                        }
                        let image_btn = ui.add_enabled(has_results && self.site_finder_start_time.is_none() && !self.site_finder_suppression_work.is_busy() && self.site_finder_export_rx.is_none(), egui::Button::new("Export Image..."))
                            .on_hover_text("Renders the entire result set over freshly fetched map tiles at the map's current zoom level and saves a PNG. Zoom the map to the level of detail you want first; very large areas step the zoom down to fit an 8192px image.").on_disabled_hover_text("Retain candidates and finish the active scan, live ranking and any export first.");
                        if image_btn.clicked() {
                            let (tx, rx) = std::sync::mpsc::channel(); self.site_finder_export_rx = Some(rx);
                            self.site_finder_export_control = Default::default();
                            crate::app::site_export::export_image_snapshots_cancellable(
                                self.site_finder_results.clone(), self.site_finder_overlay_results.clone(),
                                crate::app::site_export::ImageExportOptions { opacity: self.site_finder_opacity, blend_mode: self.site_finder_blend_mode, map_zoom: self.map_manager.memory.zoom(), base_map: self.map_manager.base_map },
                                tx, crate::app::repaint_wake(ui.ctx()), self.site_finder_export_control.clone(),
                            );
                        }
                        if self.site_finder_export_rx.is_some() && ui.button("Cancel Site Finder export").on_hover_text("Stop the active Site Finder export and keep any previous destination file.").clicked() { self.site_finder_export_control.cancel(); }
                    });
        if let Some(status) = &self.site_finder_export_status {
            ui.label(status);
        }
        if ui.add_enabled(self.site_finder_start_time.is_none() && self.site_finder_export_rx.is_none(), egui::Button::new("Clear results")).on_hover_text("Remove retained candidates, pins, overlays and saved assumptions. Save the scan first if you want to reuse it.").on_disabled_hover_text("Finish or cancel the active scan/export before clearing results.").clicked() {
                            self.site_finder_version = self.site_finder_version.wrapping_add(1);
                            self.site_finder_cancel_flag.store(
                                self.site_finder_version,
                                std::sync::atomic::Ordering::SeqCst,
                            );
                            (self.site_finder_tx, self.site_finder_rx) =
                                crate::site_results::latest_channel();
                            self.reset_site_water_snapshot();
                            self.invalidate_site_rankings();
                            self.site_finder_suppression_work.cancel();
                            self.site_finder_results = std::sync::Arc::new(Default::default());
                            self.site_finder_overlay_results = std::sync::Arc::new(Default::default());
                            self.site_finder_overlay_baseline = 0;
                            self.highlighted_site = None;
                            self.site_finder_vector_work.cancel();
                            self.site_finder_raster_work.cancel();
                            self.site_finder_raster = None;
                            self.site_finder_raster_bounds = None;
                            self.site_finder_raster_multiply_pixels = None;
                            self.site_finder_vector_cache = None;
                            self.site_finder_render_revision =
                                self.site_finder_render_revision.wrapping_add(1);
                            self.site_finder_status = "Ready".to_string();
                            self.site_finder_progress = 0.0;
                            self.site_finder_start_time = None;            self.site_workbench.shortlist.clear();
            self.site_finder_completed_assumptions = None;
            self.site_finder_scan_assumptions = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::site_finder_window;
    use crate::app::test_frame::RunTestFrame;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn legacy_gpu_snapshot_does_not_claim_mixed_execution() {
        let mut saved = crate::engine::site_assumptions::test_snapshot();
        saved.backend = "gpu".into();
        assert_eq!(super::saved_scan_label(&saved), "Legacy fast (single GPU)");
        saved.backend = "fast_cpu_gpu_v1".into();
        assert_eq!(super::saved_scan_label(&saved), "Fast (CPU + GPUs)");
        saved.backend = "cpu".into();
        assert_eq!(super::saved_scan_label(&saved), "Full quality (CPU)");
    }

    #[test]
    fn fast_compatibility_does_not_require_an_initialized_gpu() {
        assert!(
            super::fast_scan_unavailable_reason(
                &crate::engine::propagation::PropagationSettings::default(),
                &crate::engine::site_assumptions::SiteFinderRadioAssumptions::legacy_default(),
                false,
            )
            .is_none()
        );
        assert!(
            super::fast_scan_unavailable_reason(
                &crate::engine::propagation::PropagationSettings::default(),
                &crate::engine::site_assumptions::SiteFinderRadioAssumptions::legacy_default(),
                true,
            )
            .unwrap()
            .contains("Full quality")
        );
    }

    #[test]
    fn scan_buttons_select_separate_models_and_full_survives_fast_restrictions() {
        use crate::engine::site_finder::SiteScanMode;
        let context = egui::Context::default();
        let mut rectangles = [egui::Rect::NOTHING; 2];
        let mut chosen = None;
        let mut render = |events: Vec<egui::Event>, reason: Option<&str>| {
            context.run_test_frame(
                egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 400.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    let actions = super::scan_mode_actions(
                        ui,
                        None,
                        true,
                        reason,
                        ["estimate", "not calibrated"],
                    );
                    rectangles = actions.rectangles;
                    chosen = actions.chosen;
                },
            );
            (rectangles, chosen)
        };
        let (rects, _) = render(vec![], None);
        for (index, expected) in [SiteScanMode::FullQuality, SiteScanMode::Fast]
            .into_iter()
            .enumerate()
        {
            let pos = rects[index].center();
            let events = vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            assert_eq!(render(events, None).1, Some(expected));
        }
        let (rects, _) = render(vec![], Some("Full quality required"));
        let pos = rects[0].center();
        let click = vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        assert_eq!(
            render(click, Some("Full quality required")).1,
            Some(SiteScanMode::FullQuality)
        );
        let pos = rects[1].center();
        let click = vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        assert_eq!(render(click, Some("Full quality required")).1, None);
    }

    #[test]
    fn opening_window_renders_without_deadlocking_context() {
        let (finished_tx, finished_rx) = mpsc::channel();
        // Keep a recursive Context lock from hanging the entire test process.
        let worker = std::thread::spawn(move || {
            let context = egui::Context::default();
            for size in [
                egui::vec2(1600.0, 900.0),
                egui::vec2(480.0, 640.0),
                egui::vec2(320.0, 240.0),
            ] {
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
                for _ in 0..3 {
                    context.run_test_frame(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            ..Default::default()
                        },
                        |ui| {
                            let shown = site_finder_window(ui.ctx())
                                .show(ui.ctx(), |ui| {
                                    ui.label("Site Finder opening regression");
                                })
                                .expect("Site Finder must be open");
                            assert!(shown.response.rect.is_finite());
                            assert!(shown.response.rect.is_positive());
                            let _ = ui.ctx().global_style();
                        },
                    );
                }
            }
            finished_tx.send(()).unwrap();
        });
        match finished_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(()) => worker.join().expect("Site Finder frame worker panicked"),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!("Site Finder opening deadlocked the egui Context")
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                worker.join().expect("Site Finder frame worker panicked");
                panic!("Site Finder frame worker did not finish");
            }
        }
    }
}
