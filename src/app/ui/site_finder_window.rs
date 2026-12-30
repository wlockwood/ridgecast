//! Site Finder workbench: next-scan controls, live ranking, and retained evidence.
use super::{companion_guide, site_score};
use crate::app::RidgeCastApp;
use crate::engine::site_finder::SiteScanMode;
use crate::engine::site_finder::constraints::{
    PlacementInput, PlacementRules, PlacementSettings, PlacementTerrain, SiteFacts,
};
use crate::jobs::SiteFinderResult;

fn placement_controls(
    ui: &mut egui::Ui,
    settings: &mut PlacementSettings,
    layers: &[crate::vector_layers::VectorOverlay],
    enabled: bool,
) -> egui::Response {
    let tip = "Finish or stop the current scan before editing placement constraints.";
    ui.small("Hard limits apply to Site Finder and repeater chains. Scores and diversity only rank survivors. Permission remains unverified unless you choose a willing host layer.");
    ui.add_enabled_ui(enabled,|ui|{
        for (label,value,help) in [
            ("Allowed polygons",&mut settings.include,"Use the union of polygon interiors, excluding their holes."),
            ("Excluded polygons",&mut settings.exclude,"Exclude polygons and their boundaries, even inside an allowed area."),
            ("Willing hosts",&mut settings.hosts,"Use only exact, user-confirmed host points. Choose Height at Hex Center. Refinement cannot move a host."),
            ("Access lines",&mut settings.roads,"Choose a line layer for the nearest access distance limit. Distances are straight-line estimates."),
        ] {
            let selected=value.as_ref().map_or("None",|id|layers.iter().find(|l|&l.id==id).map_or("Unavailable",|l|l.name.as_str()));
            egui::ComboBox::from_label(label).selected_text(selected).show_ui(ui,|ui|{
                ui.selectable_value(value,None,"None").on_hover_text("Clear this layer constraint.");
                for layer in layers {
                    ui.selectable_value(value,Some(layer.id.clone()),&layer.name).on_hover_text(help);
                }
            }).response.on_hover_text(help).on_disabled_hover_text(tip);
        }
        if settings.hosts.is_some(){
            ui.small("Use Height at Hex Center for exact host locations. Host searches skip refinement.");
        }
        for (label,value,initial,max,help) in [
            ("Access (m)",&mut settings.max_access_m,100.,1e6,"Maximum distance to an access line. Missing access evidence requires review."),
            ("Slope (°)",&mut settings.max_slope_deg,15.,90.,"Maximum terrain slope from four cached elevation samples 30 m away. Missing samples require review."),
            ("Mount height (m)",&mut settings.max_height_m,10.,3000.,"Maximum configured antenna height above its chosen ground or surface reference."),
            ("Cost per site",&mut settings.cost_per_site,100.,1e12,"Installation cost per new radio, in the same currency as the budget."),
            ("Budget",&mut settings.budget,500.,1e12,"Total installation budget for one candidate or the whole chain. Missing costs require review."),
        ] {
            ui.horizontal(|ui|{
                let mut active=value.is_some();
                if ui.checkbox(&mut active,label).on_hover_text(help).on_disabled_hover_text(tip).changed(){ *value=active.then_some(initial); }
                if let Some(value)=value {
                    ui.add(crate::app::ui::drag_value(value).range(0.0..=max)).on_hover_text(help).on_disabled_hover_text(tip);
                }
            });
        }
        ui.horizontal(|ui|{
            let help="Maximum number of new radios for an individual site or an entire chain.";
            let mut active=settings.kits.is_some();
            if ui.checkbox(&mut active,"Kit budget").on_hover_text(help).on_disabled_hover_text(tip).changed(){settings.kits=active.then_some(1);}
            if let Some(kits)=&mut settings.kits{
                ui.add(egui::DragValue::new(kits)).on_hover_text(help).on_disabled_hover_text(tip);
            }
        });
        ui.checkbox(&mut settings.require_permission,"Require confirmed permission").on_hover_text("Keep unverified locations out of the feasible set. Select a point layer of willing hosts to confirm permission.").on_disabled_hover_text(tip)
    }).inner
}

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
    target_points: bool,
) -> Option<String> {
    if target_points {
        Some(
            "Target points evaluates direct paths on CPU using your selected propagation model. Use Full quality."
                .into(),
        )
    } else if !propagation.supports_gpu() {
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

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SiteTargetSpec {
    Node(crate::graph::models::NodeId),
    MapPoint {
        id: u64,
        label: String,
        lat: f64,
        lon: f64,
    },
}

pub(crate) struct PendingPlacement {
    pub input: PlacementInput,
    pub coverage: Option<crate::engine::site_finder::ExistingCoverageSource>,
    pub water:
        std::sync::Arc<std::sync::Mutex<Option<crate::map::water_vector::WaterVectorSnapshot>>>,
}

struct PinVerification {
    key: (u64, u64, u64, u64, PlacementTerrain),
    input: PlacementInput,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    reply: std::sync::mpsc::Receiver<
        Result<crate::engine::site_finder::constraints::PlacementDecision, String>,
    >,
    decision: Option<Result<crate::engine::site_finder::constraints::PlacementDecision, String>>,
}
impl Drop for PinVerification {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(crate) struct SiteFinderUiState {
    pub finalists: crate::app::site_workflows::FinalistUi,
    pub pending: Option<PendingPlacement>,
    pin: Option<PinVerification>,
    pub locked_bounds: Option<(f64, f64, f64, f64)>,
    pub results_tab: bool,
    pub show_raw: bool,
    pub shortlist_only: bool,
    pub shortlist: Vec<SiteFinderResult>,
    pub targets: Vec<SiteTargetSpec>,
    pub picking_targets: bool,
    pub next_point_id: u64,
    pub fit_rx: Option<FitRequest>,
    pub guide: companion_guide::CompanionGuide,
}

impl Default for SiteFinderUiState {
    fn default() -> Self {
        Self {
            finalists: Default::default(),
            pending: None,
            pin: None,
            locked_bounds: None,
            results_tab: false,
            show_raw: false,
            shortlist_only: false,
            shortlist: Vec::new(),
            targets: Vec::new(),
            picking_targets: false,
            next_point_id: 1,
            fit_rx: None,
            guide: companion_guide::CompanionGuide::new(
                "site-finder-workbench",
                "site-finder-guide",
            ),
        }
    }
}

impl SiteFinderUiState {
    pub(crate) fn reset_for_document(&mut self) {
        self.finalists = Default::default();
        self.pending = None;
        self.pin = None;
        self.targets.clear();
        self.picking_targets = false;
        self.next_point_id = 1;
        self.shortlist.clear();
        self.fit_rx = None;
    }

    pub(crate) fn prune_missing_nodes(&mut self, mesh: &crate::graph::routing::MeshNetwork) {
        self.targets.retain(|target| match target {
            SiteTargetSpec::Node(id) => mesh.get_node(*id).is_some(),
            SiteTargetSpec::MapPoint { .. } => true,
        });
    }

    pub(crate) fn has_node_target(&self, id: crate::graph::models::NodeId) -> bool {
        self.targets
            .iter()
            .any(|target| matches!(target, SiteTargetSpec::Node(existing) if *existing == id))
    }

    pub(crate) fn add_node_target(&mut self, id: crate::graph::models::NodeId) -> bool {
        if self.has_node_target(id)
            || self.targets.len() >= crate::engine::site_assumptions::MAX_TARGET_POINTS
        {
            return false;
        }
        self.targets.push(SiteTargetSpec::Node(id));
        true
    }

    pub(crate) fn toggle_node_target(&mut self, id: crate::graph::models::NodeId) -> bool {
        if let Some(pos) = self
            .targets
            .iter()
            .position(|target| matches!(target, SiteTargetSpec::Node(existing) if *existing == id))
        {
            self.targets.remove(pos);
            true
        } else {
            self.add_node_target(id)
        }
    }

    pub(crate) fn add_map_point(&mut self, lat: f64, lon: f64) -> bool {
        if !lat.is_finite()
            || !lon.is_finite()
            || self.targets.len() >= crate::engine::site_assumptions::MAX_TARGET_POINTS
        {
            return false;
        }
        let id = self.next_point_id.max(1);
        self.next_point_id = id.saturating_add(1);
        self.targets.push(SiteTargetSpec::MapPoint {
            id,
            label: format!("Point {id}"),
            lat,
            lon,
        });
        true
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

/// Actions triggered from one frame of the candidate table, plus test layout bounds.
struct CandidateTableActions {
    toggled_pin: Option<(SiteFinderResult, bool)>,
    selected: Option<SiteFinderResult>,
    #[cfg(test)]
    grid_rect: egui::Rect,
    #[cfg(test)]
    first_site_rect: egui::Rect,
    #[cfg(test)]
    first_adjusted_rect: egui::Rect,
}

/// Renders the ranked candidate table with `TextWrapMode::Extend` so `egui::Grid` measures
/// column widths from content instead of wrapping cells at the 40 pt minimum column width.
fn candidate_table_grid(
    ui: &mut egui::Ui,
    rows: &[SiteFinderResult],
    snapshot: Option<&crate::engine::site_assumptions::SiteScanAssumptions>,
    shortlist: &[SiteFinderResult],
    highlighted: Option<&SiteFinderResult>,
    show_raw: bool,
) -> CandidateTableActions {
    let compact = ui.available_width() < if show_raw { 380.0 } else { 310.0 };
    let mut toggled_pin = None;
    let mut selected_site = None;
    #[cfg(test)]
    let mut first_site_rect = egui::Rect::NOTHING;
    #[cfg(test)]
    let mut first_adjusted_rect = egui::Rect::NOTHING;

    let _grid_response = ui.scope(|ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        egui::Grid::new("site-candidate-table")
            .num_columns(if show_raw { 4 } else { 3 })
            .min_col_width(0.0)
            .striped(true)
            .spacing(egui::vec2(12.0, 6.0))
            .show(ui, |ui| {
                ui.strong("Pin");
                ui.strong("Site");
                ui.strong("Adjusted");
                if show_raw {
                    ui.strong("Raw");
                }
                ui.end_row();
                for (index, site) in rows.iter().enumerate() {
                    let key = candidate_key(site);
                    let pinned = shortlist.iter().any(|row| candidate_key(row) == key);
                    if ui
                        .button(if pinned { "★" } else { "☆" })
                        .on_hover_text(if pinned {
                            "Remove this candidate from the shortlist."
                        } else {
                            "Pin this candidate to the shortlist for this retained scan."
                        })
                        .clicked()
                    {
                        toggled_pin = Some((site.clone(), pinned));
                    }
                    let (lat, lon) = crate::app::site_rankings::candidate_position(site);
                    let is_selected = highlighted.is_some_and(|row| candidate_key(row) == key);
                    let label = if compact {
                        format!("#{}  {:.4}\n       {:.4}", index + 1, lat, lon)
                    } else {
                        format!("#{}  {:.4}, {:.4}", index + 1, lat, lon)
                    };
                    let site_resp = ui
                        .selectable_label(is_selected, label)
                        .on_hover_text("Select this candidate, highlight its tile, and center the map on its evaluated transmitter origin. Selection survives live ranking changes.");
                    if site_resp.clicked() {
                        selected_site = Some(site.clone());
                    }
                    let _adjusted_resp = ui
                        .label(egui::RichText::new(format!("{:.1}", site.score)).monospace())
                        .on_hover_ui(|ui| site_score::show(ui, site, snapshot));
                    #[cfg(test)]
                    if index == 0 {
                        first_site_rect = site_resp.rect;
                        first_adjusted_rect = _adjusted_resp.rect;
                    }
                    if show_raw {
                        ui.label(egui::RichText::new(format!("{:.1}", site.base_score)).monospace())
                            .on_hover_ui(|ui| site_score::show(ui, site, snapshot));
                    }
                    ui.end_row();
                }
            })
            .response
    });

    CandidateTableActions {
        toggled_pin,
        selected: selected_site,
        #[cfg(test)]
        grid_rect: _grid_response.inner.rect,
        #[cfg(test)]
        first_site_rect,
        #[cfg(test)]
        first_adjusted_rect,
    }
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
        self.poll_finalists(ui.ctx());
        let context = ui.ctx().clone();
        self.site_scan
            .site_workbench
            .prune_missing_nodes(&self.mesh);
        if !self.site_scan.show_site_finder_window
            || self.site_settings.objective
                != crate::engine::site_assumptions::SiteScoringObjective::TargetPoints
        {
            self.site_scan.site_workbench.picking_targets = false;
        }
        if let Some(request) = &self.site_scan.site_workbench.fit_rx
            && let Ok(bounds) = request.receiver.try_recv()
        {
            let current = request.epoch == self.network_document.epoch
                && request.version == self.site_scan.version;
            self.site_scan.site_workbench.fit_rx = None;
            if current && let Some((w, s, e, n)) = bounds {
                self.fit_bounds(w, e, s, n);
            }
        }
        self.site_scan.site_workbench.guide.sync(
            self.site_scan.show_site_finder_window,
            self.guides.site_finder_guide_auto_show,
        );
        let mut parent_rect = None;
        if self.site_scan.show_site_finder_window {
            let mut open = true;
            let previous = self.site_finder_settings();
            let suppression = (
                self.site_settings.cluster_radius,
                self.site_settings.jealousy,
            );
            let terrain = self.poll_site_finder_terrain_estimate(&context);
            let shown = site_finder_window(&context)
                .open(&mut open)
                .show(&context, |ui| {
                    ui.style_mut().wrap_mode=Some(egui::TextWrapMode::Wrap);
                    ui.horizontal_wrapped(|ui| {
                        ui.strong("Find promising transmitter locations");
                        let guide_button = ui.button("Guide").on_hover_text("Open Site Finder's Companion Guide. It explains the workflow and closes with this window.");
                        if guide_button.clicked() { self.site_scan.site_workbench.guide.reopen(Some(guide_button.id)); }
                        ui.menu_button("Results…", |ui| { self.site_file_actions(ui); }).response.on_hover_text("Save or import a complete scan, export an image, or clear retained results.");
                    });
                    ui.separator();
                    // The footer's height is measured last frame (185 pt guess on the first) so the
                    // panes can be sized to leave it visible; on a very short window the whole
                    // body scrolls with the footer inline instead.
                    let footer_id=egui::Id::new("site-run-footer-height");
                    let footer_height=ui.data(|data|data.get_temp::<f32>(footer_id)).unwrap_or(185.0);
                    if ui.available_height() < footer_height + 90.0 {
                        egui::ScrollArea::vertical()
                            .id_salt("site-small-window")
                            .min_scrolled_height(0.0)
                            .max_height(ui.available_height().max(0.0))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.selectable_value(&mut self.site_scan.site_workbench.results_tab, false, "Controls").on_hover_text("Choose search options and adjust live candidate diversity.");
                                    ui.selectable_value(&mut self.site_scan.site_workbench.results_tab, true, "Results").on_hover_text("Inspect retained candidates and their recorded score calculations.");
                                });
                                if self.site_scan.site_workbench.results_tab {
                                    self.site_results_pane(ui, true);
                                } else {
                                    self.site_controls_pane(ui);
                                }
                                ui.separator();
                                self.site_run_controls(ui, terrain.as_ref());
                            });
                        return;
                    }
                    // Reserve the measured run area before laying out the scrollable panes.
                    let body_height = (ui.available_height() - footer_height).max(0.0);
                    let narrow = ui.available_width() < 710.0;
                    if narrow {
                        ui.horizontal(|ui| {
                            ui.selectable_value(&mut self.site_scan.site_workbench.results_tab, false, "Controls").on_hover_text("Choose the next search and adjust diversity on retained results.");
                            ui.selectable_value(&mut self.site_scan.site_workbench.results_tab, true, "Results").on_hover_text("Inspect candidates, saved inputs and score calculations.");
                        });
                        egui::ScrollArea::vertical()
                            .id_salt("site-narrow-body")
                            .auto_shrink([false, true])
                            .min_scrolled_height(0.0)
                            .max_height((body_height - 25.0).max(0.0))
                            .show(ui, |ui| {
                                if self.site_scan.site_workbench.results_tab {
                                    self.site_results_pane(ui, true);
                                } else {
                                    self.site_controls_pane(ui);
                                }
                            });
                    } else {
                        let panes = ui.horizontal_top(|ui| {
                            ui.allocate_ui_with_layout(egui::vec2(330.0, body_height), egui::Layout::top_down(egui::Align::Min), |ui| {
                                egui::ScrollArea::vertical().id_salt("site-controls").auto_shrink([false, true]).min_scrolled_height(0.0).max_height(body_height).show(ui, |ui| { self.site_controls_pane(ui); });
                            });
                            let (_, divider) = ui.allocate_space(egui::vec2(ui.spacing().item_spacing.x, 0.0));
                            ui.allocate_ui_with_layout(egui::vec2(ui.available_width().max(0.0), body_height), egui::Layout::top_down(egui::Align::Min), |ui| {
                                egui::ScrollArea::vertical().id_salt("site-results").auto_shrink([false, true]).min_scrolled_height(0.0).max_height(body_height).show(ui, |ui| { self.site_results_pane(ui, false); });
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
            self.site_scan.show_site_finder_window = open;
            if suppression
                != (
                    self.site_settings.cluster_radius,
                    self.site_settings.jealousy,
                )
            {
                self.request_site_suppression(
                    self.site_settings.cluster_radius,
                    self.site_settings.jealousy,
                    &context,
                );
            }
            if previous != self.site_finder_settings() || !open {
                self.save_site_finder_settings();
            }
        }
        self.site_scan.site_workbench.guide.sync(
            self.site_scan.show_site_finder_window,
            self.guides.site_finder_guide_auto_show,
        );
        let response = self.site_scan.site_workbench.guide.show(
            &context,
            parent_rect,
            &companion_guide::SITE_FINDER_GUIDE,
            &mut self.guides.site_finder_guide_auto_show,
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
        let bounds = self
            .site_scan
            .site_workbench
            .locked_bounds
            .or(self.visible_bounds);
        ui.small(if self.site_scan.site_workbench.locked_bounds.is_some() {
            "Locked area · retained while you inspect the map"
        } else {
            "Current map view · captured when a scan starts"
        });
        ui.horizontal(|ui| {
            let mut locked = self.site_scan.site_workbench.locked_bounds.is_some();
            if ui.add_enabled(bounds.is_some(), egui::Checkbox::new(&mut locked, "Lock current area")).on_hover_text("Keep this view's geographic bounds for the next scan while panning to inspect candidates. Unlock to follow the map again.").on_disabled_hover_text("The map area is not available yet.").changed() {
                self.site_scan.site_workbench.locked_bounds = if locked { bounds } else { None };
            }
            if ui.add_enabled(bounds.is_some(), egui::Button::new("Show boundary")).on_hover_text("Fit the map to the next scan's area. Lock it first to keep that area while inspecting sites.").on_disabled_hover_text("The map area is not available yet.").clicked() && let Some((w,s,e,n)) = bounds { self.fit_bounds(w,e,s,n); }
        });
        ui.checkbox(&mut self.site_settings.exclude_fully_water, "Exclude fully water tiles").on_hover_text("Skip a tile when its whole footprint is confirmed water. RidgeCast checks cached regional water polygons first and falls back to cached land cover when the regional result is unknown. Mixed shoreline and island tiles and areas that remain unknown stay eligible. This setting controls repeater placement. Water coverage value is a separate setting. Clear the checkbox to consider offshore sites.");
        ui.separator();
        ui.strong("Next scan");
        ui.horizontal_wrapped(|ui| {
            ui.label("Quality");
            for (label, radius, refinement, clutter) in [("Fast",200.0,0,false),("Balanced",100.0,1,true),("Detailed",30.0,2,true)] {
                let selected = self.site_scan.resolution_m == radius && self.site_settings.recursion == refinement && self.site_settings.use_land_cover == clutter;
                if ui.add(super::selection_button(selected, label)).on_hover_text(format!("Set tile radius to {}, refinement depth to {refinement}, and clutter to {clutter}. Radios, score objective and live diversity stay as chosen.", self.unit_system.height(radius))).clicked() {
                    self.site_scan.resolution_m = radius; self.site_settings.recursion = refinement; self.site_settings.use_land_cover = clutter; self.site_settings.show_resolution_preview = true;
                }
            }
        });
        let previous_radius = self.site_scan.resolution_m;
        crate::app::units::height_input(
            ui,
            self.unit_system,
            &mut self.site_scan.resolution_m,
            1.0..=500.0,
            "Scan tile radius",
            1.0,
            "Center-to-corner radius of each candidate hex. Enter an exact size or use the adjacent scale and its live map preview. Halving the radius creates about four times as many candidates on the next scan.",
        );
        let units = self.unit_system;
        let mut preview_size = units.height_unit(self.site_scan.resolution_m);
        if ui
            .add(
                crate::app::ui::slider(
                    &mut preview_size,
                    units.height_unit(1.0)..=units.height_unit(500.0),
                )
                .show_value(false)
                .logarithmic(true)
                .text("Preview scan tile size"),
            )
            .on_hover_text(
                "Drag to change the candidate hex size and see its footprint on the map.",
            )
            .changed()
        {
            self.site_scan.resolution_m =
                units.meters_from_short_unit(preview_size).clamp(1.0, 500.0);
        }
        if self.site_scan.resolution_m != previous_radius {
            self.site_settings.show_resolution_preview = true;
        }
        ui.small(format!(
            "Neighbor center spacing ≈ {}",
            self.unit_system
                .height(self.site_scan.resolution_m * 3.0_f64.sqrt())
        ));
        use crate::engine::site_assumptions::{
            MAX_TARGET_POINTS, SiteScoringObjective, SiteTargetDirection, TargetScoringMode,
        };
        let old_objective = self.site_settings.objective;
        egui::ComboBox::from_id_salt("site-objective")
            .selected_text(old_objective.label())
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut self.site_settings.objective,
                    SiteScoringObjective::Geographic,
                    SiteScoringObjective::Geographic.label(),
                )
                .on_hover_text("Rank sites by sums of grade contributions across 360 radial rays: good 1, fair 0.5, marginal 0.1, unserved −0.1, with water/shore weighting.");
                ui.selectable_value(
                    &mut self.site_settings.objective,
                    SiteScoringObjective::Population,
                    SiteScoringObjective::Population.label(),
                )
                .on_hover_text("Rank sites by area-weighted WorldPop density in covered ray sectors, plus a small geographic tie-breaker. Scores are not counts of distinct people served.");
                ui.selectable_value(
                    &mut self.site_settings.objective,
                    SiteScoringObjective::TargetPoints,
                    SiteScoringObjective::TargetPoints.label(),
                )
                .on_hover_text("Score direct downlink, uplink, or two-way paths to selected map points or network nodes. Runs in Full quality (CPU).");
            })
            .response
            .on_hover_text("Choose what the next scan should optimize. Retained scores keep their original objective.");
        if old_objective != self.site_settings.objective
            && self.site_settings.objective == SiteScoringObjective::Population
            && let Some(area) = bounds
        {
            let required = crate::app::site_finder_population::evaluation_bounds(
                area,
                None,
                self.coverage_settings.range_m,
            );
            if let Some(country) =
                crate::engine::population::country_codes_for_bounds(&required).first()
            {
                self.site_scan.population_ui.set_country(country);
            }
        }
        if self.site_settings.objective == SiteScoringObjective::Population {
            let area = bounds.map(|area| {
                crate::app::site_finder_population::evaluation_bounds(
                    area,
                    None,
                    self.coverage_settings.range_m,
                )
            });
            self.site_scan
                .population_ui
                .show(ui, &self.population_manager, area);
        }
        if self.site_settings.objective == SiteScoringObjective::TargetPoints {
            ui.group(|ui| {
                let target_count = self.site_scan.site_workbench.targets.len();
                let at_cap = target_count >= MAX_TARGET_POINTS;
                ui.horizontal(|ui| {
                    ui.strong("Target points & nodes");
                    ui.small(format!("{target_count} / {MAX_TARGET_POINTS} selected"));
                });
                ui.horizontal_wrapped(|ui| {
                    let picking = self.site_scan.site_workbench.picking_targets;
                    let pick_label = if picking {
                        "Done picking"
                    } else {
                        "Pick on map"
                    };
                    let pick_resp = ui
                        .add_enabled(
                            picking || !at_cap,
                            super::selection_button(picking, pick_label),
                        )
                        .on_hover_text(
                            "Click the map to add target points, or click existing nodes on the map to toggle them. Press Esc or click Done picking to finish.",
                        )
                        .on_disabled_hover_text(format!(
                            "Maximum of {MAX_TARGET_POINTS} targets reached. Remove a target first to pick another."
                        ));
                    if pick_resp.clicked() {
                        self.site_scan.site_workbench.picking_targets = !picking;
                        if self.site_scan.site_workbench.picking_targets {
                            self.packet_delivery.map_interaction =
                                crate::app::packet_delivery::PacketMapInteraction::None;
                        }
                    }

                    let mut addable_selected: Vec<crate::graph::models::NodeId> = self
                        .selection.selected_nodes
                        .iter()
                        .copied()
                        .filter(|id| {
                            self.mesh.get_node(*id).is_some()
                                && !self.site_scan.site_workbench.has_node_target(*id)
                        })
                        .collect();
                    addable_selected.sort_unstable();
                    let can_add_selected = !addable_selected.is_empty() && !at_cap;
                    let add_sel_tip = if addable_selected.is_empty() {
                        "Select one or more network nodes not already in the target list."
                    } else if at_cap {
                        "Target limit reached. Remove a target before adding more nodes."
                    } else {
                        "Add the currently selected map/network nodes to the target list."
                    };
                    if ui
                        .add_enabled(can_add_selected, egui::Button::new("Add selected nodes"))
                        .on_hover_text("Add all currently selected nodes on the map or Network panel to the target list.")
                        .on_disabled_hover_text(add_sel_tip)
                        .clicked()
                    {
                        for id in addable_selected {
                            if !self.site_scan.site_workbench.add_node_target(id) {
                                break;
                            }
                        }
                    }

                    let mut all_nodes: Vec<(crate::graph::models::NodeId, String)> = self
                        .mesh
                        .nodes()
                        .map(|node| (node.id, node.name.clone()))
                        .collect();
                    all_nodes.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()).then(a.0.cmp(&b.0)));
                    ui.menu_button("Add node…", |ui| {
                        if all_nodes.is_empty() {
                            ui.small("No nodes in this network yet.");
                        } else {
                            egui::ScrollArea::vertical()
                                .max_height(200.0)
                                .show(ui, |ui| {
                                    for (node_id, name) in &all_nodes {
                                        let included = self.site_scan.site_workbench.has_node_target(*node_id);
                                        let label = if included {
                                            format!("✓ {name}")
                                        } else {
                                            name.clone()
                                        };
                                        let tip = if included {
                                            "Remove this node from the target list."
                                        } else {
                                            "Add this node to the target list."
                                        };
                                        if ui
                                            .add_enabled(
                                                included || self.site_scan.site_workbench.targets.len() < MAX_TARGET_POINTS,
                                                egui::Button::selectable(included, label),
                                            )
                                            .on_hover_text(tip)
                                            .on_disabled_hover_text(format!(
                                                "Maximum of {MAX_TARGET_POINTS} targets reached."
                                            ))
                                            .clicked()
                                        {
                                            self.site_scan.site_workbench.toggle_node_target(*node_id);
                                        }
                                    }
                                });
                        }
                    })
                    .response
                    .on_hover_text("Choose existing network nodes or markers to add or remove from the target list.");

                    if ui
                        .add_enabled(target_count > 0, egui::Button::new("Clear"))
                        .on_hover_text("Remove all target points and nodes from the list.")
                        .on_disabled_hover_text("No targets are currently selected.")
                        .clicked()
                    {
                        self.site_scan.site_workbench.targets.clear();
                    }
                });

                if self.site_scan.site_workbench.targets.is_empty() {
                    ui.small("Pick points on the map or add network nodes to define where you want coverage.");
                } else {
                    let mut remove_index = None;
                    let mut center_on = None;
                    egui::ScrollArea::vertical()
                        .id_salt("site-target-list")
                        .max_height(130.0)
                        .show(ui, |ui| {
                            for (index, target) in self.site_scan.site_workbench.targets.iter().enumerate() {
                                ui.horizontal(|ui| {
                                    let (label, coords, tip) = match target {
                                        SiteTargetSpec::Node(node_id) => {
                                            if let Some(node) = self.mesh.get_node(*node_id) {
                                                let rx_note = if node.node_type
                                                    == crate::graph::models::NodeType::Marker
                                                {
                                                    "Uses Site Finder's reference target radio (Marker)."
                                                } else {
                                                    "Uses this node's own receiver profile."
                                                };
                                                (
                                                    format!("T{} · Node: {}", index + 1, node.name),
                                                    (node.lat, node.lon),
                                                    format!(
                                                        "Center map on {} ({:.5}, {:.5}). {rx_note}",
                                                        node.name, node.lat, node.lon
                                                    ),
                                                )
                                            } else {
                                                (
                                                    format!("T{} · Missing node", index + 1),
                                                    (0.0, 0.0),
                                                    "Node no longer exists.".to_string(),
                                                )
                                            }
                                        }
                                        SiteTargetSpec::MapPoint {
                                            label, lat, lon, ..
                                        } => (
                                            format!("T{} · {label}: {lat:.4}, {lon:.4}", index + 1),
                                            (*lat, *lon),
                                            format!(
                                                "Center map on {label} ({lat:.5}, {lon:.5}). Uses Site Finder's reference target radio."
                                            ),
                                        ),
                                    };
                                    if ui.button(label).on_hover_text(tip).clicked() {
                                        center_on = Some(coords);
                                    }
                                    if ui
                                        .small_button("×")
                                        .on_hover_text("Remove this target from the scan.")
                                        .clicked()
                                    {
                                        remove_index = Some(index);
                                    }
                                });
                            }
                        });
                    if let Some((lat, lon)) = center_on {
                        self.map_manager
                            .memory
                            .center_at(walkers::Position::new(lon, lat));
                    }
                    if let Some(index) = remove_index {
                        self.site_scan.site_workbench.targets.remove(index);
                    }
                }
                egui::ComboBox::from_label("Path direction")
                    .selected_text(self.site_settings.target_direction.label())
                    .show_ui(ui, |ui| {
                        for direction in SiteTargetDirection::ALL {
                            let tip = match direction {
                                SiteTargetDirection::Downlink => "The candidate site transmits to each target.",
                                SiteTargetDirection::Uplink => "Each target transmits back to the candidate site.",
                                SiteTargetDirection::TwoWay => "Evaluate both directions and score each target by its weaker margin.",
                            };
                            ui.selectable_value(
                                &mut self.site_settings.target_direction,
                                direction,
                                direction.label(),
                            ).on_hover_text(tip);
                        }
                    })
                    .response
                    .on_hover_text("Direction is relative to the candidate site. Two-way requires both paths to qualify.");
                ui.small("Radio nodes use their own profiles. Map points and markers use the reference target radio in either direction.");

                egui::ComboBox::from_label("Target scoring")
                    .selected_text(self.site_settings.target_scoring_mode.label())
                    .show_ui(ui, |ui| {
                        for mode in TargetScoringMode::ALL {
                            let tip = match mode {
                                TargetScoringMode::Balanced => {
                                    "Sums each target's usable fade margin from Marginal up to Good, plus 1% of margin above Good as a tie-breaker. Prevents one very close target from masking weak or unreached targets."
                                }
                                TargetScoringMode::Minimum => {
                                    "Scores each hex by its weakest target's fade margin (dB). Best when every selected target needs reliable coverage and no target can be left behind."
                                }
                                TargetScoringMode::Mean => {
                                    "Scores each hex by the arithmetic mean of fade margins (dB) across all selected targets. Best paired with a minimum fade margin so one very strong link cannot hide a blocked target."
                                }
                                TargetScoringMode::UsableSum => {
                                    "Sums fade margin above the Marginal threshold across all targets (unreached targets contribute 0). Useful when some targets may be unreachable and you want maximum total usable headroom."
                                }
                            };
                            ui.selectable_value(
                                &mut self.site_settings.target_scoring_mode,
                                mode,
                                mode.label(),
                            )
                            .on_hover_text(tip);
                        }
                    })
                    .response
                    .on_hover_text("Choose how per-target fade margins are combined into a candidate hexel's score.");

                ui.checkbox(
                    &mut self.site_settings.target_min_fade_margin_enabled,
                    "Require minimum fade margin",
                )
                .on_hover_text("Exclude any candidate hex where at least one selected target has a fade margin below this threshold (or unavailable path data), so the heatmap and Top 10 focus on qualifying sites.");
                if self.site_settings.target_min_fade_margin_enabled {
                    crate::app::ui::numeric_field(
                        ui,
                        "Minimum fade margin",
                        crate::app::ui::number_input(&mut self.site_settings.target_min_fade_margin_db, -20.0..=60.0, 0.5, "dB"),
                        "Require this fade margin at every selected target. The default is 10 dB.",
                    );
                }
            });
        } else {
            self.show_site_finder_existing_coverage_controls(ui);
        }
        ui.separator();
        ui.group(|ui| {
            ui.horizontal(|ui| { ui.strong("Candidate diversity"); ui.colored_label(egui::Color32::from_rgb(80,185,125),"Updates live"); });
            let retained_radius = self.site_scan.completed_assumptions.as_ref().or(self.site_scan.scan_assumptions.as_ref()).map_or(self.site_scan.resolution_m,|snapshot|snapshot.resolution_m);
            ui.add(crate::app::ui::slider(&mut self.site_settings.cluster_radius,0..=32).text("Neighborhood · hex steps")).on_hover_text("Compare sites within this many map cells at the same scan resolution. Weaker neighbors move down the ranking. Zero turns this off.");
            ui.small(format!("≈ {} on {} grid", self.unit_system.height(self.site_settings.cluster_radius as f64 * 3.0_f64.sqrt() * retained_radius), if self.site_scan.results.is_empty() { "next scan" } else { "retained scan" }));
            ui.add_enabled(self.site_settings.cluster_radius>0,crate::app::ui::slider(&mut self.site_settings.jealousy,0.0..=1.0).step_by(0.01).text("Jealousy")).on_hover_text("Raise this to push weaker sites farther down when a better site is nearby, even if their scores are close. Changes the ranking without recalculating coverage.").on_disabled_hover_text("Set Neighborhood above zero to compare nearby sites.");
            ui.horizontal_wrapped(|ui| {
                if ui.button("Gentler").on_hover_text("Lower Jealousy by 0.1 so weaker sites near a better site move down less.").clicked() { self.site_settings.jealousy = (self.site_settings.jealousy-0.1).max(0.0); }
                if ui.button("Stronger").on_hover_text("Raise Jealousy by 0.1 so weaker sites near a better site move down more.").clicked() { self.site_settings.jealousy = (self.site_settings.jealousy+0.1).min(1.0); }
                if ui.add_enabled(self.site_scan.completed_assumptions.is_some(),egui::Button::new("Restore scan values")).on_hover_text("Restore the radius and jealousy saved with this scan, then recompute display scores from its raw scores.").on_disabled_hover_text("Load or complete a scan with recorded inputs to restore its diversity settings.").clicked() && let Some(snapshot)=&self.site_scan.completed_assumptions {
                    self.site_settings.cluster_radius=snapshot.cluster_radius;self.site_settings.jealousy=snapshot.cluster_jealousy;
                }
            });
            if self.site_scan.suppression_work.is_busy() { ui.small("Updating ranking…"); }
            if self.site_scan.start_time.is_some() { ui.small("Live changes apply when this scan finishes."); }
        });
        ui.separator();
        ui.strong("Comparison baseline");
        if self.site_settings.objective
            == crate::engine::site_assumptions::SiteScoringObjective::TargetPoints
        {
            use crate::engine::site_assumptions::SiteTargetDirection;
            let arrow = match self.site_settings.target_direction {
                SiteTargetDirection::Downlink => "→",
                SiteTargetDirection::Uplink => "←",
                SiteTargetDirection::TwoWay => "↔",
            };
            ui.small(format!(
                "Candidate {} {arrow} {} target(s)",
                self.site_settings.radio.transmitter.name,
                self.site_scan.site_workbench.targets.len()
            ));
            ui.small(format!(
                "Map point and marker radio · {}",
                self.site_settings.radio.receiver.name
            ));
            ui.small(format!(
                "{} MHz · direct paths · {}",
                self.mesh.frequency_mhz,
                self.radio_settings.propagation_settings.model.label()
            ));
        } else {
            ui.small(format!(
                "TX {} → RX {}",
                self.site_settings.radio.transmitter.name, self.site_settings.radio.receiver.name
            ));
            ui.small(format!(
                "{} MHz · {} range · {}",
                self.mesh.frequency_mhz,
                self.unit_system.distance(self.coverage_settings.range_m),
                self.radio_settings.propagation_settings.model.label()
            ));
        }
        ui.small("Keep radios fixed when comparing scans; tile size, objective and data also affect scores.");
        if ui.link("Coverage's test radio is separate").on_hover_text("Highlight the separate Coverage test-radio settings in the workbench. Site Finder uses the radio profiles shown here.").clicked() {self.coverage_settings.flash_test_node_until=Some(std::time::Instant::now()+std::time::Duration::from_millis(1500));}
        self.site_radio_ui(ui);
        ui.collapsing("Placement constraints",|ui|{
            placement_controls(ui,&mut self.site_settings.placement,&self.vectors.overlays,self.site_scan.start_time.is_none());
        }).header_response.on_hover_text("Screen every candidate and repeater before RF scoring. These limits are shared with the chain planner for this document.");
        let old_node_scoring = (
            self.site_settings.factor_in_ambient_noise,
            self.site_settings.water_weight,
            self.site_settings.coastline_attenuation,
            self.site_settings.water_coastline_distance_km,
        );
        ui.collapsing("Advanced scan options", |ui| {
            crate::app::ui::integer_stepper(
                ui,
                "Refinement depth",
                &mut self.site_settings.recursion,
                0..=5,
                "Refine the top ten diversity-adjusted candidates at each level. Each level adds at most about 70 candidates.",
            );
            ui.checkbox(&mut self.site_settings.use_land_cover,"Land-cover clutter").on_hover_text("Include trees/buildings in path profiles and endpoint canopy attenuation. Unknown classification can make ray samples unavailable; acquiring missing data adds time.");
            ui.checkbox(&mut self.site_settings.factor_in_ambient_noise,"Environmental noise").on_hover_text("Raise the selected receiver's scoring floor by modeled environmental noise at the candidate; requested atmospheric noise is evaluated at each receiving sample. Uses land cover/population and receiver noise figure and bandwidth; these are model estimates, not noise measurements.");
            egui::ComboBox::from_label("Candidate placement").selected_text(self.site_settings.sample_mode.label()).show_ui(ui, |ui| {
                for mode in crate::engine::site_finder::SiteSampleMode::ALL { ui.selectable_value(&mut self.site_settings.sample_mode,mode,mode.label()).on_hover_text(match mode {
                    crate::engine::site_finder::SiteSampleMode::HexCenter=>"Place the test transmitter at the cell center using its ground elevation.",
                    crate::engine::site_finder::SiteSampleMode::HexAverage=>"Place it at the cell center using average sampled ground elevation; this is a virtual model origin.",
                    crate::engine::site_finder::SiteSampleMode::HexHighest=>"Place it at the highest sampled ground point in the cell.",
                    crate::engine::site_finder::SiteSampleMode::HexHighestLandCover=>"Place it atop the highest sampled ground plus clutter; inspect and validate the saved canopy origin before creating a node.",
                }); }
            }).response.on_hover_text("Choose the position/elevation used for each hypothetical candidate transmitter. Saved results retain the actual evaluated origin.");
            let radial_objective = self.site_settings.objective
                != crate::engine::site_assumptions::SiteScoringObjective::TargetPoints;
            let radial_only_tip = "Applies to Geographic coverage and Population radial scans. Target points evaluate each selected target directly.";
            water_coverage_value(ui, &mut self.site_settings.water_weight, radial_objective, radial_only_tip);
            ui.add_enabled(
                radial_objective,
                egui::Checkbox::new(&mut self.site_settings.coastline_attenuation,"Shoreline weighting"),
            )
            .on_hover_text("Successful nearshore water samples keep more value, decreasing exponentially toward the water-value floor with distance to land along the sampled ray.")
            .on_disabled_hover_text(radial_only_tip);
            if radial_objective && self.site_settings.coastline_attenuation {
                let mut meters=f64::from(self.site_settings.water_coastline_distance_km)*1000.0;
                if crate::app::units::distance_input(ui,self.unit_system,&mut meters,100.0..=50_000.0,"Shore falloff distance","At this distance from sampled land, about 37% of water value above the deep-water floor remains. Changing it affects the next scan.").changed() { self.site_settings.water_coastline_distance_km=(meters/1000.0) as f32; }
            }
            if ui.button("Reset search options").on_hover_text("Restore tile size, refinement, objective, target scoring options, water eligibility, clutter, noise, placement and coverage exclusion. Preserve picked targets, radios, live diversity and appearance.").clicked() {
                self.site_settings.placement=Default::default();
                let d=crate::config::SiteFinderSettings::default();self.site_scan.resolution_m=d.resolution_m;self.site_settings.recursion=d.recursion;self.site_settings.objective=d.effective_objective();self.site_settings.target_scoring_mode=d.target_scoring_mode;self.site_settings.target_direction=d.target_direction;self.site_settings.target_min_fade_margin_enabled=d.target_min_fade_margin_enabled;self.site_settings.target_min_fade_margin_db=d.target_min_fade_margin_db;self.site_settings.exclude_fully_water=d.exclude_fully_water;self.site_settings.use_land_cover=d.use_land_cover;self.site_settings.factor_in_ambient_noise=d.factor_in_ambient_noise;self.site_settings.sample_mode=d.sample_mode;self.site_settings.water_weight=d.water_weight;self.site_settings.coastline_attenuation=d.coastline_attenuation;self.site_settings.water_coastline_distance_km=d.water_coastline_distance_km;self.site_settings.skip_existing_coverage=d.skip_existing_coverage;self.site_settings.existing_coverage_threshold=d.existing_coverage_threshold;self.site_settings.show_resolution_preview=true;
            }
        }).header_response.on_hover_text("Less frequent next-scan controls: refinement, terrain/clutter, noise, placement and water/shore weighting.");
        if old_node_scoring
            != (
                self.site_settings.factor_in_ambient_noise,
                self.site_settings.water_weight,
                self.site_settings.coastline_attenuation,
                self.site_settings.water_coastline_distance_km,
            )
        {
            self.clear_node_site_scores();
        }
    }

    /// Re-evaluate the exact selected origin on an immutable input, including
    /// pins from saved scans. Replacement layers and moves orphan old replies.
    pub(crate) fn verify_site_placement(&mut self, ui: &mut egui::Ui, lat: f64, lon: f64) -> bool {
        let settings = &self.site_settings.placement;
        if !settings.active() {
            self.site_scan.site_workbench.pin = None;
            if self
                .site_scan
                .completed_assumptions
                .as_ref()
                .is_some_and(|s| s.placement.is_some())
            {
                ui.small("Historical placement. Restore the constraints or start a new unrestricted scan.");
                return false;
            }
            return self.site_scan.site_workbench.pending.is_none();
        }
        let Some(saved) = &self.site_scan.completed_assumptions else {
            return false;
        };
        let height = saved.radio.transmitter.antenna_height_agl;
        let Ok(revision) = PlacementTerrain::capture(&self.terrain_manager) else {
            self.site_scan.site_workbench.pin = None;
            ui.small("Terrain is changing. Waiting to verify placement…");
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
            return false;
        };
        let key = (
            lat.to_bits(),
            lon.to_bits(),
            height.to_bits(),
            self.site_scan.version,
            revision,
        );
        let slot = &mut self.site_scan.site_workbench.pin;
        if slot.as_ref().is_none_or(|pin| {
            pin.key != key || !pin.input.current(settings, &self.vectors.overlays)
        }) {
            *slot = None;
            let input = match PlacementInput::capture(settings, &self.vectors.overlays) {
                Ok(input) => input,
                Err(error) => {
                    ui.small(error);
                    return false;
                }
            };
            let (tx, reply) = std::sync::mpsc::channel();
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            *slot = Some(PinVerification {
                key,
                input: input.clone(),
                cancel: cancel.clone(),
                reply,
                decision: None,
            });
            let terrain = self.terrain_manager.clone();
            let ctx = ui.ctx().clone();
            rayon::spawn(move || {
                let result = PlacementRules::compile(&input, &|| {
                    cancel.load(std::sync::atomic::Ordering::Relaxed)
                })
                .and_then(|rules| {
                    if !revision.current(&terrain) {
                        return Err(PlacementTerrain::CHANGED.into());
                    }
                    let site = rules.terrain_facts(SiteFacts::new(lat, lon, height), &terrain);
                    let decision = rules.evaluate(&site);
                    if !revision.current(&terrain) {
                        return Err(PlacementTerrain::CHANGED.into());
                    }
                    Ok(decision)
                });
                if tx.send(result).is_ok() {
                    ctx.request_repaint();
                }
            });
        }
        let Some(pin) = slot.as_mut() else {
            return false;
        };
        if pin.decision.is_none() {
            pin.decision = match pin.reply.try_recv() {
                Ok(result) => Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some(Err("Placement verification stopped.".into()))
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
            };
        }
        match &pin.decision {
            Some(Ok(decision)) => {
                ui.small(format!("Current placement · {}", decision.reason()));
                decision.accepted()
                    && revision.current(&self.terrain_manager)
                    && self.site_scan.start_time.is_none()
            }
            Some(Err(error)) => {
                ui.small(error);
                false
            }
            None => {
                ui.small("Checking current placement…");
                false
            }
        }
    }

    /// Ranked candidate table plus the saved-inputs summary. Scores shown come from the retained
    /// scan's frozen assumptions, not from the current controls; a banner flags when they differ.
    /// `tabbed` is true when Controls and Results are on separate tabs rather than side-by-side.
    fn site_results_pane(&mut self, ui: &mut egui::Ui, tabbed: bool) {
        if self.experimental_enabled() {
            self.finalist_controls(ui);
        }
        let total = self.site_scan.results.len() + self.site_scan.overlay_results.len();
        ui.strong(format!("Candidates · {total} retained"));
        ui.small(&self.site_scan.status);
        let snapshot = self
            .site_scan
            .completed_assumptions
            .clone()
            .or(self.site_scan.scan_assumptions.clone());
        if let Some(saved) = &snapshot {
            if let Some(report) = &saved.placement {
                ui.small(format!("Placement at scan time · {}", report.summary()));
            }
            if !self.site_placement_current(saved.placement.as_ref()) {
                ui.colored_label(ui.visuals().warn_fg_color,"Historical ranking. Placement inputs or terrain changed or were reloaded. Select a pin to check the current limits.");
            }
        }
        if total > 0
            || snapshot
                .as_ref()
                .is_some_and(|saved| saved.target_points.is_some())
        {
            if let Some(saved) = &snapshot {
                ui.collapsing("Saved scan inputs",|ui| {
                    ui.small(format!("TX {} → RX {} · {:.1} kHz",saved.radio.transmitter.name,saved.radio.receiver.name,saved.radio.receiver.noise_equivalent_bandwidth_hz/1000.0));
                    if let Some(tp) = &saved.target_points {
                        ui.small(format!("{} MHz · direct paths to {} target(s) · {} tiles · {} · {:?}",saved.frequency_mhz,tp.targets.len(),self.unit_system.height(saved.resolution_m),saved_scan_label(saved),saved.sampling));
                        let min_note = tp.min_fade_margin_db.map_or_else(|| "none".into(), |db| format!("{db:.1} dB"));
                        ui.small(format!("Objective: Target points ({}, {}, min margin {min_note}); thresholds {:.1}/{:.1}/{:.1} dB; clutter {}; noise {}; exclude water {}.",tp.direction.label(),tp.mode.label(),saved.thresholds_db[0],saved.thresholds_db[1],saved.thresholds_db[2],saved.use_land_cover_clutter,saved.factor_in_noise,saved.exclude_fully_water));
                    } else {
                        ui.small(format!("{} MHz · {} range · {} tiles · {} · {:?}",saved.frequency_mhz,self.unit_system.distance(saved.range_m),self.unit_system.height(saved.resolution_m),saved_scan_label(saved),saved.sampling));
                        ui.small(format!("Objective: {}; thresholds {:.1}/{:.1}/{:.1} dB; clutter {}; noise {}; exclude water {}.",if saved.grade_by_population {"Population"}else{"Geographic"},saved.thresholds_db[0],saved.thresholds_db[1],saved.thresholds_db[2],saved.use_land_cover_clutter,saved.factor_in_noise,saved.exclude_fully_water));
                    }
                    ui.small(&saved.data_availability);
                }).header_response.on_hover_text("Immutable inputs used for these retained results. Editing controls changes the next scan; diversity and appearance update this scan live.");
                let target_settings_differ = if let Some(saved_tp) = &saved.target_points {
                    self.site_settings.objective
                        != crate::engine::site_assumptions::SiteScoringObjective::TargetPoints
                        || self.site_settings.target_scoring_mode != saved_tp.mode
                        || self.site_settings.target_direction != saved_tp.direction
                        || self
                            .site_settings
                            .target_min_fade_margin_enabled
                            .then_some(self.site_settings.target_min_fade_margin_db)
                            != saved_tp.min_fade_margin_db
                        || self.resolve_site_targets() != saved_tp.targets
                } else {
                    self.site_settings.objective != saved.objective()
                        || self.coverage_settings.range_m != saved.range_m
                        || settings_differ(
                            self.site_settings.water_weight as f64,
                            saved.water_weight,
                        )
                        || self.site_settings.coastline_attenuation != saved.coastline_attenuation
                        || settings_differ(
                            self.site_settings.water_coastline_distance_km as f64 * 1000.0,
                            saved.coastline_falloff_m,
                        )
                        || self.site_finder_coverage_cutoff() != saved.coverage_cutoff_db
                };
                if self.site_settings.radio != saved.radio
                    || self.site_scan.resolution_m != saved.resolution_m
                    || self.mesh.frequency_mhz != saved.frequency_mhz
                    || self.radio_settings.propagation_settings != saved.propagation
                    || target_settings_differ
                    || self.site_settings.use_land_cover != saved.use_land_cover_clutter
                    || self.site_settings.factor_in_ambient_noise != saved.factor_in_noise
                    || self.site_settings.sample_mode != saved.sampling
                    || self.site_settings.exclude_fully_water != saved.exclude_fully_water
                    || self.site_settings.recursion != saved.refinement_depth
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
            ui.checkbox(&mut self.site_scan.site_workbench.show_raw,"Raw score").on_hover_text("Show each candidate's score before live diversity reduces it. Hover either score for the recorded calculation.");
            ui.checkbox(&mut self.site_scan.site_workbench.shortlist_only,"Shortlist").on_hover_text("Show only candidates you pinned with the star action; pins last for this retained scan.");
            if ui.add_enabled(total>0 && self.site_scan.start_time.is_none() && self.site_scan.site_workbench.fit_rx.is_none(),egui::Button::new("Fit results")).on_hover_text("Fit the map to the saved scan area. For legacy results, calculate candidate bounds on a background worker.").on_disabled_hover_text("Complete or stop the scan and wait for any previous fit request. Retained candidates are required.").clicked() {
                if let Some(saved)=&snapshot { let(w,s,e,n)=saved.bounds;self.fit_bounds(w,e,s,n); }
                else {
                    let base=self.site_scan.results.clone();let overlays=self.site_scan.overlay_results.clone();let context=ui.ctx().clone();
                    let(sender,receiver)=std::sync::mpsc::channel();self.site_scan.site_workbench.fit_rx=Some(FitRequest { epoch:self.network_document.epoch,version:self.site_scan.version,receiver });
                    std::thread::spawn(move || {
                        let mut bounds=None;
                        for site in base.iter().chain(overlays.iter()) {bounds=Some(bounds.map_or((site.lon,site.lat,site.lon,site.lat),|(w,s,e,n):(f64,f64,f64,f64)|(w.min(site.lon),s.min(site.lat),e.max(site.lon),n.max(site.lat))));}
                        drop(base);drop(overlays);let _=sender.send(bounds);context.request_repaint();
                    });
                }
            }
            ui.menu_button("Appearance",|ui| {
                let opacity=self.site_display.opacity;let blend=self.site_display.blend_mode;
                let mut opacity_percent = (self.site_display.opacity * 100.0).round() as u32;
                if ui.add(crate::app::ui::slider(&mut opacity_percent, 0..=100).suffix("%").text("Overlay opacity"))
                    .on_hover_text("Change heatmap transparency. This affects appearance only.")
                    .changed() {
                    self.site_display.opacity = opacity_percent as f32 / 100.0;
                }
                for mode in [crate::display::OverlayBlendMode::Normal,crate::display::OverlayBlendMode::Multiply] { ui.selectable_value(&mut self.site_display.blend_mode,mode,mode.label()).on_hover_text("Normal alpha blends the heatmap; Multiply preserves more map texture. Neither changes candidate scores."); }
                if opacity!=self.site_display.opacity || blend!=self.site_display.blend_mode { self.site_display.raster=None;self.site_display.raster_multiply_pixels=None;self.site_display.vector_cache=None;self.site_display.render_revision=self.site_display.render_revision.wrapping_add(1); }
            }).response.on_hover_text("Change the result overlay's opacity and blend mode.");
        });
        if tabbed
            && ui
                .button("Adjust diversity")
                .on_hover_text("Open the controls for spreading high-ranked candidates across the map. Uses the results from this scan.")
                .clicked()
        {
            self.site_scan.site_workbench.results_tab = false;
        }
        if total == 0 {
            ui.add_space(20.0);
            ui.label("Choose the area and search options, then choose Full quality or Fast.");
            return;
        }
        ui.small("Diversity-adjusted score · hover for math and frozen inputs");
        let ranked = self.site_scan.top_sites.frame(
            self.site_scan.results_revision,
            &self.site_scan.results,
            &self.site_scan.overlay_results,
            || crate::app::repaint_wake(ui.ctx()),
        );
        let rows: Vec<_> = if self.site_scan.site_workbench.shortlist_only {
            self.site_scan.site_workbench.shortlist.clone()
        } else {
            ranked
                .as_ref()
                .map(|rows| rows.to_vec())
                .unwrap_or_default()
        };
        if ranked.is_none() && !self.site_scan.site_workbench.shortlist_only {
            ui.small("Ranking candidates…");
        }
        let table = candidate_table_grid(
            ui,
            &rows,
            snapshot.as_deref(),
            &self.site_scan.site_workbench.shortlist,
            self.site_scan.highlighted_site.as_ref(),
            self.site_scan.site_workbench.show_raw,
        );
        if let Some((site, was_pinned)) = table.toggled_pin {
            let key = candidate_key(&site);
            if was_pinned {
                self.site_scan
                    .site_workbench
                    .shortlist
                    .retain(|row| candidate_key(row) != key);
            } else {
                self.site_scan.site_workbench.shortlist.push(site);
            }
            if self.site_scan.suppression_work.is_busy() {
                self.request_site_suppression(
                    self.site_settings.cluster_radius,
                    self.site_settings.jealousy,
                    ui.ctx(),
                );
            }
        }
        if let Some(site) = table.selected {
            let (lat, lon) = crate::app::site_rankings::candidate_position(&site);
            self.site_scan.highlighted_site = Some(site);
            self.map_manager
                .memory
                .center_at(walkers::Position::new(lon, lat));
            if self.site_scan.suppression_work.is_busy() {
                self.request_site_suppression(
                    self.site_settings.cluster_radius,
                    self.site_settings.jealousy,
                    ui.ctx(),
                );
            }
        }
        ui.separator();
        self.site_scan.site_candidate_export_ui(ui);
        if let Some(site) = self.site_scan.highlighted_site.clone() {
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
        let area = self
            .site_scan
            .site_workbench
            .locked_bounds
            .or(self.visible_bounds);
        let exact_hosts = self.site_settings.placement.hosts.is_some();
        let candidates = area
            .filter(|_| !exact_hosts)
            .map(|(w, s, e, n)| {
                // Global-grid cells are projected using these fixed scales. Area is divided by
                // a regular hexagon's area (1.5*sqrt(3)*r^2, r = center-to-corner radius). Each
                // refinement level adds at most ~70 candidates (top 10 x 7 children).
                let square_m = ((e - w)
                    * (n - s)
                    * crate::engine::site_finder::GRID_LAT_M_PER_DEG
                    * crate::engine::site_finder::GRID_LON_M_PER_DEG)
                    .max(0.0);
                square_m / (1.5 * 3.0_f64.sqrt() * self.site_scan.resolution_m.powi(2))
                    + self.site_settings.recursion as f64 * 70.0
            })
            .unwrap_or(0.0);
        ui.horizontal_wrapped(|ui| {
            if exact_hosts {
                ui.small("Exact host count pending worker validation · no grid refinement");
            } else {
                ui.small(format!("≈ {:.0} candidates before water eligibility",candidates));
            }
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
        let scanning = self.site_scan.start_time.is_some();
        let scan_blocker = self.site_finder_scan_blocker();
        let fast_reason = fast_scan_unavailable_reason(
            &self.radio_settings.propagation_settings,
            &self.site_settings.radio,
            self.site_settings.factor_in_ambient_noise
                && self.mesh.config.ambient_noise.atmospheric.is_some(),
            self.site_settings.objective
                == crate::engine::site_assumptions::SiteScoringObjective::TargetPoints,
        );
        let full_eta = if exact_hosts {
            "host count pending".into()
        } else {
            self.site_eta_label(candidates)
        };
        ui.horizontal_wrapped(|ui| {
            if let Some(mode) = scan_mode_actions(ui, scan_blocker, area.is_some(), fast_reason.as_deref(), [full_eta.as_str(), "not calibrated"]).chosen {
                self.site_scan.current_recursion = 0;
                self.start_site_finder(ui.ctx(), mode, None, None);
            }
            let (stop,help)=if self.site_scan.site_workbench.pending.is_some() {
                ("Stop constrained scan","Discard this run and keep the previous completed ranking.")
            } else {
                ("Stop and keep results","Cancel the active scan and retain all candidates already received. Live diversity then updates these partial results.")
            };
            if ui.add_enabled(scanning,egui::Button::new(stop)).on_hover_text(help).on_disabled_hover_text("No Site Finder scan is running.").clicked() {self.stop_site_scan(ui.ctx());}
        });
        ui.small("Full quality keeps the selected CPU model. Fast shares an approximation across CPU workers and available GPUs.");
        if let Some(reason) = fast_reason {
            ui.small(format!("Fast unavailable: {reason}"));
        }
        if (!self.site_scan.results.is_empty() || !self.site_scan.overlay_results.is_empty())
            && !scanning
        {
            ui.small(
                "Starting a new scan replaces these results. Save the scan from Results… first.",
            );
        }
        if scanning {
            ui.add(
                egui::ProgressBar::new(self.site_scan.progress)
                    .show_percentage()
                    .text(format!(
                        "{} · {}",
                        self.site_scan
                            .scan_assumptions
                            .as_deref()
                            .map_or("Unknown mode", saved_scan_label),
                        self.site_scan.status
                    )),
            );
        }
        if self.site_scan.export_rx.is_some() {
            ui.horizontal_wrapped(|ui| {
                ui.spinner(); ui.label("Result export is running…");
                if ui.button("Cancel export").on_hover_text("Cancel the active result export. The existing destination file is preserved until a successful replacement is ready.").clicked() { self.site_scan.export_control.cancel(); }
            });
        }
        if let Some(status) = &self.site_scan.export_status {
            ui.small(status);
        }
    }
}

/// Workload flags that materially affect Full quality CPU Site Finder throughput.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SiteFinderWorkloadKey {
    pub model: crate::engine::propagation::PropagationModel,
    pub use_land_cover: bool,
    pub grade_by_population: bool,
    pub factor_in_ambient_noise: bool,
    pub atmospheric_noise: bool,
    pub target_count: Option<usize>,
}

/// Session-observed Full quality CPU throughput for a specific Site Finder workload.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SiteFinderObservedThroughput {
    pub key: SiteFinderWorkloadKey,
    pub candidates_per_sec: f64,
}

/// Scales linearly for 1–16 logical threads, then tapers the SMT tail up to 24.0 at 32+ threads.
fn effective_site_finder_workers(logical_workers: usize) -> f64 {
    let clamped = logical_workers.max(1);
    clamped.min(16) as f64 + clamped.saturating_sub(16).min(16) as f64 * 0.5
}

/// Coarse warm-terrain Full quality CPU duration estimate when neither benchmark calibration
/// nor a matching session scan exists. Cost depends on candidate count, propagation model,
/// active scoring features, and worker count—not evaluation range, because every candidate
/// always evaluates 360 rays × 64 profile points.
fn generic_site_estimate_seconds(
    candidates: f64,
    workload: SiteFinderWorkloadKey,
    logical_workers: usize,
) -> f64 {
    if !candidates.is_finite() || candidates <= 0.0 {
        return 0.0;
    }
    let base_per_worker = match workload.model {
        crate::engine::propagation::PropagationModel::ItmLongleyRice => 7.0,
        crate::engine::propagation::PropagationModel::ItuRP1812 => 9.0,
        crate::engine::propagation::PropagationModel::ItuRP1812Complete => 1.0,
    };
    let mut feature_factor = 1.0;
    if workload.use_land_cover {
        feature_factor *= 2.0;
    }
    if workload.grade_by_population {
        feature_factor *= 1.25;
    }
    if workload.factor_in_ambient_noise {
        feature_factor *= if workload.atmospheric_noise { 1.5 } else { 1.1 };
    }
    let rate = effective_site_finder_workers(logical_workers) * base_per_worker;
    let radial_seconds = candidates / rate * feature_factor;
    if let Some(target_count) = workload.target_count {
        radial_seconds * (target_count.max(1) as f64 / 360.0).max(0.01)
    } else {
        radial_seconds
    }
}

/// Records or replaces a valid session-observed Full quality CPU throughput sample.
pub(crate) fn record_observed_site_throughput(
    rates: &mut Vec<SiteFinderObservedThroughput>,
    key: SiteFinderWorkloadKey,
    candidates_per_sec: f64,
) {
    if !candidates_per_sec.is_finite() || candidates_per_sec <= 0.0 {
        return;
    }
    if let Some(existing) = rates.iter_mut().find(|entry| entry.key == key) {
        existing.candidates_per_sec = candidates_per_sec;
    } else {
        rates.push(SiteFinderObservedThroughput {
            key,
            candidates_per_sec,
        });
    }
}

/// Formats the Full quality CPU ETA caption, preferring benchmark calibration, then a matching
/// session scan rate, and finally the generic warm-terrain heuristic.
fn format_site_eta_label(
    candidates: f64,
    benchmark: Option<crate::performance::Estimate>,
    observed: &[SiteFinderObservedThroughput],
    workload: SiteFinderWorkloadKey,
    logical_workers: usize,
) -> String {
    if let Some(estimate) = benchmark {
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
    if let Some(sample) = observed.iter().find(|entry| {
        entry.key == workload
            && entry.candidates_per_sec.is_finite()
            && entry.candidates_per_sec > 0.0
    }) {
        let seconds = if candidates.is_finite() && candidates > 0.0 {
            candidates / sample.candidates_per_sec
        } else {
            0.0
        };
        return format!(
            "{} · recent scan",
            crate::coverage_eta::format_coverage_eta(seconds)
        );
    }
    let seconds = generic_site_estimate_seconds(candidates, workload, logical_workers);
    format!(
        "{} · generic",
        crate::coverage_eta::format_coverage_eta(seconds)
    )
}

impl RidgeCastApp {
    /// Duration caption for a Full quality scan of about `candidates` tiles. Uses the benchmark
    /// calibration when this workload has one, then a matching session scan, else a generic guess.
    fn site_eta_label(&self, candidates: f64) -> String {
        let is_target_points = self.site_settings.objective
            == crate::engine::site_assumptions::SiteScoringObjective::TargetPoints;
        let is_population = self.site_settings.objective
            == crate::engine::site_assumptions::SiteScoringObjective::Population;
        let target_count = is_target_points.then(|| {
            let directions = if self.site_settings.target_direction
                == crate::engine::site_assumptions::SiteTargetDirection::TwoWay
            {
                2
            } else {
                1
            };
            self.site_scan.site_workbench.targets.len().max(1) * directions
        });
        let compatible = !is_target_points
            && !self.site_settings.use_land_cover
            && !is_population
            && !self.site_settings.factor_in_ambient_noise
            && self.site_settings.sample_mode
                == crate::engine::site_finder::SiteSampleMode::HexCenter
            && self.site_settings.radio.supports_gpu();
        let request = crate::performance::SiteEstimateRequest {
            backend: crate::performance::Backend::Cpu,
            candidates: candidates.ceil() as u64,
            range_m: self.coverage_settings.range_m,
            propagation: &self.radio_settings.propagation_settings,
            compatible_features: compatible,
            gpu_identity: self.gpu_engine.as_ref().map(|engine| engine.identity()),
        };
        let workload = SiteFinderWorkloadKey {
            model: self.radio_settings.propagation_settings.model,
            use_land_cover: self.site_settings.use_land_cover,
            grade_by_population: is_population,
            factor_in_ambient_noise: self.site_settings.factor_in_ambient_noise,
            atmospheric_noise: self.site_settings.factor_in_ambient_noise
                && self.mesh.config.ambient_noise.atmospheric.is_some(),
            target_count,
        };
        let logical_workers =
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        format_site_eta_label(
            candidates,
            self.performance.estimate_site(request),
            &self.site_scan.observed_rates,
            workload,
            logical_workers,
        )
    }

    /// Cancels the running scan but keeps what it already delivered. Bumping the version is the
    /// cancellation signal: workers compare it with the shared counter, and the fresh channel
    /// drops any results still in flight from the old scan.
    fn stop_site_scan(&mut self, context: &egui::Context) {
        self.site_scan.version = self.site_scan.version.wrapping_add(1);
        self.site_scan
            .cancel_flag
            .store(self.site_scan.version, std::sync::atomic::Ordering::SeqCst);
        (self.site_scan.tx, self.site_scan.rx) = crate::site_results::latest_channel();
        self.site_scan.start_time = None;
        if self.site_scan.site_workbench.pending.take().is_some() {
            self.site_scan.scan_assumptions = self.site_scan.completed_assumptions.clone();
            self.site_scan.status = "Stopped · constrained results discarded".into();
            return;
        }
        self.site_scan.status = "Stopped · partial results retained".into();
        if let Some(mut assumptions) = self.site_scan.scan_assumptions.clone() {
            std::sync::Arc::make_mut(&mut assumptions)
                .data_availability
                .push_str(" Scan stopped; retained candidates are a partial evaluation.");
            self.site_scan.completed_assumptions = Some(assumptions);
        }
        self.request_site_suppression(
            self.site_settings.cluster_radius,
            self.site_settings.jealousy,
            context,
        );
        self.site_display.raster = None;
        self.site_display.vector_cache = None;
        self.site_display.render_revision = self.site_display.render_revision.wrapping_add(1);
    }
}

impl RidgeCastApp {
    /// Controls for excluding already-covered samples from scoring. Returns true when the toggle
    /// or threshold changed. Only reads the coverage currently on the map; it does not compute any.
    fn show_site_finder_existing_coverage_controls(&mut self, ui: &mut egui::Ui) -> bool {
        use crate::engine::site_finder::ExistingCoverageThreshold;

        let mut changed = ui
            .checkbox(
                &mut self.site_settings.skip_existing_coverage,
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
        if !self.site_settings.skip_existing_coverage {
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
        let previous = self.site_settings.existing_coverage_threshold;
        egui::ComboBox::from_label("Already Served At")
            .selected_text(threshold_text(previous))
            .show_ui(ui, |ui| {
                for threshold in ExistingCoverageThreshold::ALL {
                    let tooltip = match threshold {
                        ExistingCoverageThreshold::Marginal => {
                            "Skip ground already served at Marginal or better. Candidates are \
                             ranked by ground below that threshold."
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
                        &mut self.site_settings.existing_coverage_threshold,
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
        changed |= previous != self.site_settings.existing_coverage_threshold;

        let note = if self.coverage_run.is_calculating_coverage {
            "A filtered scan waits for the active RF coverage calculation to finish.".to_string()
        } else if let Some(source) = self.current_full_coverage() {
            let cells = self.coverage_display.filter_points.len();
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

    /// Whether any retained Site Finder candidates exist, base grid or recursion overlays.
    pub(crate) fn site_finder_has_results(&self) -> bool {
        !self.site_scan.results.is_empty() || !self.site_scan.overlay_results.is_empty()
    }

    /// Exports read the retained result set, so they wait for scans, live ranking and any other
    /// export to finish.
    pub(crate) fn site_finder_export_ready(&self) -> bool {
        self.site_finder_has_results()
            && self.site_scan.start_time.is_none()
            && !self.site_scan.suppression_work.is_busy()
            && self.site_scan.export_rx.is_none()
    }

    /// Renders the result set over fresh map tiles at the current zoom and saves a PNG.
    pub(crate) fn start_site_finder_image_export(&mut self, context: &egui::Context) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.site_scan.export_rx = Some(rx);
        self.site_scan.export_control = Default::default();
        crate::app::site_export::export_image_snapshots_cancellable(
            self.site_scan.results.clone(),
            self.site_scan.overlay_results.clone(),
            crate::app::site_export::ImageExportOptions {
                opacity: self.site_display.opacity,
                blend_mode: self.site_display.blend_mode,
                map_zoom: self.map_manager.memory.zoom(),
                base_map: self.map_manager.base_map,
            },
            tx,
            crate::app::repaint_wake(context),
            self.site_scan.export_control.clone(),
        );
    }

    /// Drops retained candidates, overlays and saved assumptions, and bumps the scan version to
    /// orphan any in-flight results.
    pub(crate) fn clear_site_finder_results(&mut self) {
        self.site_scan.site_workbench.pending = None;
        self.site_scan.site_workbench.pin = None;
        self.site_scan.version = self.site_scan.version.wrapping_add(1);
        self.site_scan
            .cancel_flag
            .store(self.site_scan.version, std::sync::atomic::Ordering::SeqCst);
        (self.site_scan.tx, self.site_scan.rx) = crate::site_results::latest_channel();
        self.reset_site_water_snapshot();
        self.invalidate_site_rankings();
        self.site_scan.suppression_work.cancel();
        self.site_scan.results = std::sync::Arc::new(Default::default());
        self.site_scan.overlay_results = std::sync::Arc::new(Default::default());
        self.site_scan.overlay_baseline = 0;
        self.site_scan.highlighted_site = None;
        self.site_display.vector_work.cancel();
        self.site_display.raster_work.cancel();
        self.site_display.raster = None;
        self.site_display.raster_bounds = None;
        self.site_display.raster_multiply_pixels = None;
        self.site_display.vector_cache = None;
        self.site_display.render_revision = self.site_display.render_revision.wrapping_add(1);
        self.site_scan.status = "Ready".to_string();
        self.site_scan.progress = 0.0;
        self.site_scan.start_time = None;
        self.site_scan.site_workbench.shortlist.clear();
        self.site_scan.completed_assumptions = None;
        self.site_scan.scan_assumptions = None;
    }

    /// The Results menu: JSON export/import, image export and clear. File dialogs and all I/O
    /// run on spawned threads.
    fn site_file_actions(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let export_ready = self.site_finder_export_ready();
            if ui
                .add_enabled(export_ready, egui::Button::new("Export JSON..."))
                .on_hover_text("Saves the full result set (base grid + recursion overlays, raw scores included) so a long scan can be reloaded later.")
                .on_disabled_hover_text("Retain candidates and finish the active scan, live ranking and any export first.")
                .clicked()
            {
                self.site_scan.start_site_finder_json_export(ui.ctx());
            }
            let import_btn = ui.add_enabled(self.site_scan.start_time.is_none() && self.site_scan.import_rx.is_none() && self.site_scan.export_rx.is_none(), egui::Button::new("Import JSON..."))
                .on_hover_text("Loads retained results and original scan inputs without changing network settings. Adjust Neighborhood and Jealousy to update scores automatically; Restore scan values restores the original diversity.").on_disabled_hover_text("Finish or cancel the active scan or result operation before importing another scan.");
            if import_btn.clicked() {
                let (tx,rx) = std::sync::mpsc::channel();self.site_scan.import_rx = Some(rx); let ctx = ui.ctx().clone();
                self.site_scan.import_epoch = self.network_document.epoch;
                std::thread::spawn(move || {
                    let result = if let Some(path) = rfd::FileDialog::new().add_filter("JSON", &["json"]).pick_file() {
                        crate::app::site_export::load_results_json(&path).map(|export| (path,export)).map_err(|error|error.to_string())
                    } else { Err("Import canceled.".into()) };
                    let _=tx.send(result);ctx.request_repaint();
                });
            }
            if ui
                .add_enabled(export_ready, egui::Button::new("Export Image..."))
                .on_hover_text("Renders the entire result set over freshly fetched map tiles at the map's current zoom level and saves a PNG. Zoom the map to the level of detail you want first; very large areas step the zoom down to fit an 8192px image.")
                .on_disabled_hover_text("Retain candidates and finish the active scan, live ranking and any export first.")
                .clicked()
            {
                self.start_site_finder_image_export(ui.ctx());
            }
            if self.site_scan.export_rx.is_some() && ui.button("Cancel Site Finder export").on_hover_text("Stop the active Site Finder export and keep any previous destination file.").clicked() { self.site_scan.export_control.cancel(); }
        });
        if let Some(status) = &self.site_scan.export_status {
            ui.label(status);
        }
        if ui
            .add_enabled(self.site_scan.site_finder_clear_ready(), egui::Button::new("Clear results"))
            .on_hover_text("Remove retained candidates, stars, scan overlays and saved assumptions. Full CPU finalist pins stay in this document session.")
            .on_disabled_hover_text("Finish or cancel the active scan/export before clearing results.")
            .clicked()
        {
            self.clear_site_finder_results();
        }
    }
}

impl crate::app::state::SiteScan {
    /// Clearing only has to avoid racing an active scan or export.
    pub(crate) fn site_finder_clear_ready(&self) -> bool {
        self.start_time.is_none() && self.export_rx.is_none()
    }

    /// Saves the full result set as JSON. The file dialog and the write run on a worker thread.
    pub(crate) fn start_site_finder_json_export(&mut self, context: &egui::Context) {
        let export = crate::app::site_export::SiteFinderExport {
            schema_version: Default::default(),
            extensions: Default::default(),
            version: 2,
            resolution_m: self
                .completed_assumptions
                .as_ref()
                .map_or(self.scan_resolution_m.max(1.0), |snapshot| {
                    snapshot.resolution_m
                }),
            results: self.results.clone(),
            overlay_results: self.overlay_results.clone(),
            assumptions: self.completed_assumptions.as_deref().cloned(),
            display_suppression: self.display_suppression,
        };
        self.export_control = Default::default();
        let control = self.export_control.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.export_rx = Some(rx);
        let ctx = context.clone();
        std::thread::spawn(move || {
            let status = if let Some(path) = rfd::FileDialog::new()
                .add_filter("JSON", &["json"])
                .set_file_name("site_finder_results.json")
                .save_file()
            {
                match export.save_cancellable(&path, &control) {
                    Ok(()) => format!("Exported results to {}", path.display()),
                    Err(error) => format!("Export failed: {error}"),
                }
            } else {
                "Export canceled.".into()
            };
            let _ = tx.send(status);
            ctx.request_repaint();
        });
    }
}

fn water_coverage_value(ui: &mut egui::Ui, weight: &mut f32, enabled: bool, disabled_tip: &str) {
    let mut percent = *weight * 100.0;
    if ui
        .add_enabled(
            enabled,
            crate::app::ui::slider(&mut percent, 0.0..=100.0)
                .step_by(1.0)
                .suffix("%")
                .custom_parser(crate::app::ui::parse_percent)
                .text("Water coverage value"),
        )
        .on_hover_text("Value of serving deep water relative to serving land. At 0% deep water earns no credit and at 100% it earns the same credit as land. Independent of excluding water candidate locations. Unserved samples still cost −0.1.")
        .on_disabled_hover_text(disabled_tip)
        .changed()
    {
        *weight = percent / 100.0;
    }
}

#[cfg(test)]
mod tests {
    use super::site_finder_window;
    use crate::app::test_frame::RunTestFrame;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn water_coverage_value_accepts_a_percent_with_suffix() {
        let ctx = egui::Context::default();
        let mut weight = 0.25;
        let mut frame = |events| {
            ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    super::water_coverage_value(ui, &mut weight, true, "");
                },
            )
        };
        let output = frame(Vec::new());
        let pos = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text().ends_with('%') => {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                _ => None,
            })
            .expect("water coverage percent field is visible");
        frame(vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            frame(vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }]);
        }
        frame(vec![egui::Event::Text("50%".into())]);
        frame(vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert_eq!(weight, 0.5);
    }

    #[test]
    fn placement_constraints_recheck_pinned_origin_on_relink() {
        use super::RidgeCastApp;
        use crate::vector_layers::{VectorFeature, VectorGeometry, VectorOverlay};
        const CHILD: &str = "RIDGECAST_PLACEMENT_CHILD";
        let Some(root) = std::env::var_os(CHILD) else {
            let dir = tempfile::tempdir().unwrap();
            let child=std::process::Command::new(std::env::current_exe().unwrap())
                .current_dir(dir.path()).env(CHILD,dir.path())
                .args(["--exact","app::ui::site_finder_window::tests::placement_constraints_recheck_pinned_origin_on_relink","--nocapture"])
                .output().unwrap();
            assert!(
                child.status.success()
                    && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
                "{}",
                String::from_utf8_lossy(&child.stderr)
            );
            return;
        };
        let root = std::path::PathBuf::from(root).canonicalize().unwrap();
        assert!(root.starts_with(std::env::temp_dir().canonicalize().unwrap()));
        assert_eq!(
            root,
            std::env::current_dir().unwrap().canonicalize().unwrap()
        );
        crate::shared_config::TEST_STORAGE
            .set(root.join("cache"))
            .unwrap();
        std::fs::write(
            "terrain_config.json",
            serde_json::to_vec(&crate::engine::terrain::TerrainManagerConfig {
                downloads_offline: true,
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let context = egui::Context::default();
        let mut app = RidgeCastApp::prepare_test_desktop(&context);
        app.stop_calculations();
        app.site_scan.completed_assumptions =
            Some(crate::engine::site_assumptions::test_snapshot().into());
        let host = |lat| VectorOverlay {
            id: "hosts".into(),
            features: std::sync::Arc::new(vec![VectorFeature {
                name: None,
                geometry: VectorGeometry::Point { lat, lon: 0. },
            }]),
            ..Default::default()
        };
        app.site_settings.placement.hosts = Some("hosts".into());
        let check = |app: &mut RidgeCastApp| {
            let start = std::time::Instant::now();
            loop {
                let mut approved = false;
                context.run_test_frame(Default::default(), |ui| {
                    approved = app.verify_site_placement(ui, 1., 0.)
                });
                if app
                    .site_scan
                    .site_workbench
                    .pin
                    .as_ref()
                    .is_some_and(|pin| pin.decision.is_some())
                {
                    return approved;
                }
                assert!(start.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        app.vectors.overlays = vec![host(1.)];
        assert!(check(&mut app));
        app.vectors.overlays = vec![host(2.)];
        assert!(!check(&mut app));
    }

    #[test]
    fn placement_constraints_recheck_controls() {
        let context = egui::Context::default();
        context.set_pixels_per_point(2.);
        context.all_styles_mut(|s| {
            s.animation_time = 0.;
            s.interaction.tooltip_delay = 0.;
            s.interaction.tooltip_grace_time = 0.;
        });
        let mut settings = super::PlacementSettings::default();
        let mut render = |events: Vec<egui::Event>, enabled: bool, focus: bool, time: f64| {
            let mut rect = egui::Rect::NOTHING;
            let output = context.run_test_frame(
                egui::RawInput {
                    events,
                    time: Some(time),
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800., 700.),
                    )),
                    ..Default::default()
                },
                |ui| {
                    let response = super::placement_controls(ui, &mut settings, &[], enabled);
                    if focus {
                        response.request_focus();
                    }
                    rect = response.rect;
                },
            );
            (rect.center(), settings.require_permission, output)
        };
        render(vec![], true, false, 0.);
        let (pos, _, _) = render(vec![], true, false, 0.5);
        assert_eq!(context.pixels_per_point(), 2.);
        let click = || {
            vec![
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
            ]
        };
        assert!(!render(click(), false, false, 1.).1);
        render(vec![egui::Event::PointerMoved(pos)], true, false, 2.);
        render(vec![], true, false, 2.5);
        render(vec![], true, false, 2.75);
        let (_, _, hover) = render(vec![], true, false, 3.);
        assert!(hover.shapes.iter().any(|s|matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("unverified locations"))));
        assert!(render(click(), true, true, 4.).1);
        assert!(
            !render(
                vec![egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE
                }],
                true,
                false,
                5.
            )
            .1
        );
    }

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
                false,
            )
            .is_none()
        );
        assert!(
            super::fast_scan_unavailable_reason(
                &crate::engine::propagation::PropagationSettings::default(),
                &crate::engine::site_assumptions::SiteFinderRadioAssumptions::legacy_default(),
                true,
                false,
            )
            .unwrap()
            .contains("Full quality")
        );
        assert!(
            super::fast_scan_unavailable_reason(
                &crate::engine::propagation::PropagationSettings::default(),
                &crate::engine::site_assumptions::SiteFinderRadioAssumptions::legacy_default(),
                false,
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

    #[test]
    fn candidate_table_keeps_single_line_rows_under_parent_wrap_mode() {
        use crate::jobs::{SiteExplanation, SiteFinderResult};
        use std::sync::Arc;

        let rows: Vec<SiteFinderResult> = (0..10)
            .map(|i| SiteFinderResult {
                explanation: Arc::new(SiteExplanation::default()),
                lat: 46.8746 + i as f64 * 0.001,
                lon: -123.6168 + i as f64 * 0.001,
                score: 1227.8 - i as f32 * 30.0,
                base_score: 1250.0 - i as f32 * 25.0,
                count_good: 100,
                count_fair: 50,
                count_marg: 20,
                count_none: 10,
                count_unavailable: 0,
                resolution_m: 100.0,
            })
            .collect();

        for show_raw in [false, true] {
            let context = egui::Context::default();
            let mut last_actions = None;
            for _ in 0..4 {
                context.run_test_frame(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(600.0, 900.0),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        ui.set_width(440.0);
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                        last_actions = Some(super::candidate_table_grid(
                            ui,
                            &rows,
                            None,
                            &[],
                            None,
                            show_raw,
                        ));
                    },
                );
            }
            let actions = last_actions.expect("table rendered");
            assert!(
                actions.grid_rect.height() < 360.0,
                "table wrapped excessively (show_raw={show_raw}): {:?}",
                actions.grid_rect
            );
            assert!(
                actions.first_site_rect.height() < 30.0,
                "site cell wrapped vertically (show_raw={show_raw}): {:?}",
                actions.first_site_rect
            );
            assert!(
                actions.first_site_rect.width() > 110.0,
                "site column collapsed (show_raw={show_raw}): {:?}",
                actions.first_site_rect
            );
            assert!(
                actions.first_adjusted_rect.height() < 30.0,
                "adjusted score wrapped vertically (show_raw={show_raw}): {:?}",
                actions.first_adjusted_rect
            );
        }
    }

    #[test]
    fn generic_site_estimate_matches_fixed_ray_workload_and_scales_past_eight_workers() {
        use crate::engine::propagation::PropagationModel;

        assert_eq!(super::effective_site_finder_workers(0), 1.0);
        assert_eq!(super::effective_site_finder_workers(1), 1.0);
        assert_eq!(super::effective_site_finder_workers(8), 8.0);
        assert_eq!(super::effective_site_finder_workers(16), 16.0);
        assert_eq!(super::effective_site_finder_workers(32), 24.0);
        assert_eq!(super::effective_site_finder_workers(64), 24.0);

        let default_workload = super::SiteFinderWorkloadKey {
            model: PropagationModel::ItmLongleyRice,
            use_land_cover: true,
            grade_by_population: false,
            factor_in_ambient_noise: false,
            atmospheric_noise: false,
            target_count: None,
        };
        let seconds_8 = super::generic_site_estimate_seconds(100_000.0, default_workload, 8);
        let seconds_32 = super::generic_site_estimate_seconds(100_000.0, default_workload, 32);
        assert!(seconds_32 < seconds_8);
        assert!(
            (600.0..=2400.0).contains(&seconds_32),
            "expected ~20m ballpark for 100k candidates on 32 workers, got {seconds_32:.1}s"
        );
        assert_eq!(
            super::generic_site_estimate_seconds(0.0, default_workload, 32),
            0.0
        );
        assert_eq!(
            super::generic_site_estimate_seconds(-10.0, default_workload, 32),
            0.0
        );
        assert_eq!(
            super::generic_site_estimate_seconds(f64::NAN, default_workload, 32),
            0.0
        );
    }

    #[test]
    fn generic_site_estimate_reflects_propagation_model_and_optional_features() {
        use crate::engine::propagation::PropagationModel;

        let base = super::SiteFinderWorkloadKey {
            model: PropagationModel::ItmLongleyRice,
            use_land_cover: false,
            grade_by_population: false,
            factor_in_ambient_noise: false,
            atmospheric_noise: false,
            target_count: None,
        };
        let p1812 = super::generic_site_estimate_seconds(
            10_000.0,
            super::SiteFinderWorkloadKey {
                model: PropagationModel::ItuRP1812,
                ..base
            },
            16,
        );
        let itm = super::generic_site_estimate_seconds(10_000.0, base, 16);
        let p1812_complete = super::generic_site_estimate_seconds(
            10_000.0,
            super::SiteFinderWorkloadKey {
                model: PropagationModel::ItuRP1812Complete,
                ..base
            },
            16,
        );
        assert!(p1812 < itm && itm < p1812_complete);

        let with_clutter = super::generic_site_estimate_seconds(
            10_000.0,
            super::SiteFinderWorkloadKey {
                use_land_cover: true,
                ..base
            },
            16,
        );
        let with_pop = super::generic_site_estimate_seconds(
            10_000.0,
            super::SiteFinderWorkloadKey {
                use_land_cover: true,
                grade_by_population: true,
                ..base
            },
            16,
        );
        let with_noise = super::generic_site_estimate_seconds(
            10_000.0,
            super::SiteFinderWorkloadKey {
                use_land_cover: true,
                grade_by_population: true,
                factor_in_ambient_noise: true,
                ..base
            },
            16,
        );
        let with_atmo = super::generic_site_estimate_seconds(
            10_000.0,
            super::SiteFinderWorkloadKey {
                use_land_cover: true,
                grade_by_population: true,
                factor_in_ambient_noise: true,
                atmospheric_noise: true,
                ..base
            },
            16,
        );
        assert!(itm < with_clutter);
        assert!(with_clutter < with_pop);
        assert!(with_pop < with_noise);
        assert!(with_noise < with_atmo);
    }

    #[test]
    fn site_eta_label_prefers_benchmark_then_matching_recent_scan_then_generic() {
        use crate::engine::propagation::PropagationModel;

        let workload = super::SiteFinderWorkloadKey {
            model: PropagationModel::ItmLongleyRice,
            use_land_cover: true,
            grade_by_population: false,
            factor_in_ambient_noise: false,
            atmospheric_noise: false,
            target_count: None,
        };
        let mut observed = Vec::new();
        for bad in [0.0, -5.0, f64::NAN, f64::INFINITY] {
            super::record_observed_site_throughput(&mut observed, workload, bad);
        }
        assert!(observed.is_empty());

        super::record_observed_site_throughput(&mut observed, workload, 50.0);
        super::record_observed_site_throughput(&mut observed, workload, 100.0);
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].candidates_per_sec, 100.0);

        let benchmark = crate::performance::Estimate {
            seconds: 15.0,
            calibrated: true,
            lower_seconds: 12.0,
            upper_seconds: 18.0,
        };
        let bench_label =
            super::format_site_eta_label(1000.0, Some(benchmark), &observed, workload, 16);
        assert!(bench_label.contains("benchmark"), "{bench_label}");

        let rough_label = super::format_site_eta_label(
            1000.0,
            Some(crate::performance::Estimate {
                calibrated: false,
                ..benchmark
            }),
            &observed,
            workload,
            16,
        );
        assert!(rough_label.contains("rough baseline"), "{rough_label}");

        let recent_label = super::format_site_eta_label(1000.0, None, &observed, workload, 16);
        assert_eq!(recent_label, "~10s · recent scan");

        for other in [
            super::SiteFinderWorkloadKey {
                use_land_cover: false,
                ..workload
            },
            super::SiteFinderWorkloadKey {
                model: PropagationModel::ItuRP1812,
                ..workload
            },
            super::SiteFinderWorkloadKey {
                grade_by_population: true,
                ..workload
            },
            super::SiteFinderWorkloadKey {
                factor_in_ambient_noise: true,
                atmospheric_noise: true,
                ..workload
            },
        ] {
            let label = super::format_site_eta_label(1000.0, None, &observed, other, 16);
            assert!(label.ends_with("· generic"), "{label}");
        }
    }
}
