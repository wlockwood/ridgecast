use super::{AmateurUiState, HamEvent, node_search};
use crate::amateur::{self, OmniIntent, SearchResult};
use crate::app::RidgeCastApp;
use crate::app::ui::{self as app_ui, map_3d::MapViewCommand, peak_search, window_layout};
use crate::app::units::UnitSystem;
use crate::engine::download_tracker::{self, DownloadControlState};
use eframe::egui;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use walkers::Position;

const RESULTS_PER_PAGE: usize = 8;
const MAX_RESULTS: usize = 50;
const AUTO_GEOCODE_RESULTS: usize = 5;
const SKY_ACCENT: egui::Color32 = egui::Color32::from_rgb(56, 189, 248);

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) enum FindScope {
    #[default]
    Auto,
    Nodes,
    Peaks,
    Amateur,
    Counties,
    Address,
}

impl FindScope {
    const ALL: [Self; 6] = [
        Self::Auto,
        Self::Nodes,
        Self::Peaks,
        Self::Amateur,
        Self::Counties,
        Self::Address,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Nodes => "Nodes",
            Self::Peaks => "Peaks",
            Self::Amateur => "FCC",
            Self::Counties => "Counties",
            Self::Address => "Address",
        }
    }

    fn tooltip(self) -> &'static str {
        match self {
            Self::Auto => {
                "Auto-detect coordinates, amateur callsigns, mountain peaks, counties, or single-line addresses and network nodes."
            }
            Self::Nodes => "Search network nodes by name or shortname.",
            Self::Peaks => "Search named U.S. summits offline (USGS GNIS).",
            Self::Amateur => "Search FCC amateur radio licenses by callsign or licensee name.",
            Self::Counties => {
                "Search U.S. county boundaries (Census TIGERweb with local cache) and outline the match on the map."
            }
            Self::Address => {
                "Single-line lookup for street addresses, cities, ZIP codes, or states."
            }
        }
    }

    fn hint_text(self) -> &'static str {
        match self {
            Self::Auto => "Node, callsign, peak, county, coords, or address…",
            Self::Nodes => "Network node name or shortname…",
            Self::Peaks => "U.S. summit name, e.g. Larch Mountain or Rainier…",
            Self::Amateur => "Callsign (K7WIL, K7*) or licensee name…",
            Self::Counties => "U.S. county, e.g. King County, WA or Pierce…",
            Self::Address => "Single-line address, city/state, ZIP, or state…",
        }
    }

    fn idle_helper(self) -> &'static str {
        match self {
            Self::Auto => "Auto-detects callsigns, coordinates, mountains, counties, or addresses.",
            Self::Nodes => "Live search over this network's node names and shortnames.",
            Self::Peaks => "U.S. summit names from USGS GNIS. Available offline.",
            Self::Amateur => "Search local FCC ULS records by callsign prefix or licensee name.",
            Self::Counties => "Fetches county boundaries online once, then caches them locally.",
            Self::Address => {
                "Single-line search. Online street queries use the U.S. Census geocoder."
            }
        }
    }

    fn is_live_scope(self) -> bool {
        matches!(self, Self::Nodes | Self::Peaks)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FindSubmission {
    scope: FindScope,
    input: String,
    fcc_location: String,
}

#[derive(Clone, Copy)]
enum BadgeKind {
    Node,
    Ham,
    Peak,
    County,
    Coords,
    Address,
    Zip,
    State,
}

impl BadgeKind {
    fn label(self) -> &'static str {
        match self {
            Self::Node => "Node",
            Self::Ham => "FCC",
            Self::Peak => "Peak",
            Self::County => "County",
            Self::Coords => "Coords",
            Self::Address => "Address",
            Self::Zip => "ZIP",
            Self::State => "State",
        }
    }

    fn palette(self, dark: bool) -> (egui::Color32, egui::Color32) {
        if dark {
            match self {
                Self::Node => (
                    egui::Color32::from_rgb(20, 83, 45),
                    egui::Color32::from_rgb(187, 247, 208),
                ),
                Self::Ham => (
                    egui::Color32::from_rgb(88, 28, 135),
                    egui::Color32::from_rgb(233, 213, 255),
                ),
                Self::Peak => (
                    egui::Color32::from_rgb(120, 53, 15),
                    egui::Color32::from_rgb(254, 215, 170),
                ),
                Self::County => (
                    egui::Color32::from_rgb(12, 74, 110),
                    egui::Color32::from_rgb(186, 230, 253),
                ),
                Self::Coords => (
                    egui::Color32::from_rgb(19, 78, 74),
                    egui::Color32::from_rgb(153, 246, 228),
                ),
                Self::Address => (
                    egui::Color32::from_rgb(51, 65, 85),
                    egui::Color32::from_rgb(226, 232, 240),
                ),
                Self::Zip => (
                    egui::Color32::from_rgb(55, 48, 163),
                    egui::Color32::from_rgb(199, 210, 254),
                ),
                Self::State => (
                    egui::Color32::from_rgb(67, 56, 202),
                    egui::Color32::from_rgb(224, 231, 255),
                ),
            }
        } else {
            match self {
                Self::Node => (
                    egui::Color32::from_rgb(220, 252, 231),
                    egui::Color32::from_rgb(22, 101, 52),
                ),
                Self::Ham => (
                    egui::Color32::from_rgb(243, 232, 255),
                    egui::Color32::from_rgb(107, 33, 168),
                ),
                Self::Peak => (
                    egui::Color32::from_rgb(255, 237, 213),
                    egui::Color32::from_rgb(154, 52, 18),
                ),
                Self::County => (
                    egui::Color32::from_rgb(224, 242, 254),
                    egui::Color32::from_rgb(7, 89, 133),
                ),
                Self::Coords => (
                    egui::Color32::from_rgb(204, 251, 241),
                    egui::Color32::from_rgb(17, 94, 89),
                ),
                Self::Address => (
                    egui::Color32::from_rgb(226, 232, 240),
                    egui::Color32::from_rgb(51, 65, 85),
                ),
                Self::Zip => (
                    egui::Color32::from_rgb(224, 231, 255),
                    egui::Color32::from_rgb(55, 48, 163),
                ),
                Self::State => (
                    egui::Color32::from_rgb(224, 231, 255),
                    egui::Color32::from_rgb(67, 56, 202),
                ),
            }
        }
    }
}

fn secondary_text_color(visuals: &egui::Visuals) -> egui::Color32 {
    if visuals.dark_mode {
        egui::Color32::from_rgb(184, 194, 208)
    } else {
        egui::Color32::from_rgb(78, 88, 102)
    }
}

fn badge_for_location(desc: &str) -> BadgeKind {
    match desc {
        "Map Coordinates" => BadgeKind::Coords,
        "Zip Center" => BadgeKind::Zip,
        "State Center" => BadgeKind::State,
        _ => BadgeKind::Address,
    }
}

fn paint_badge(ui: &mut egui::Ui, kind: BadgeKind) -> egui::Response {
    let dark = ui.visuals().dark_mode;
    let (bg, fg) = kind.palette(dark);
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(egui::RichText::new(kind.label()).small().strong().color(fg))
                    .selectable(false),
            );
        })
        .response
}

fn current_map_center(app: &RidgeCastApp) -> Position {
    let center = app
        .map_manager
        .memory
        .detached()
        .unwrap_or_else(crate::app::default_map_center);
    Position::new(app_ui::normalize_lon(center.x()), center.y())
}

fn collect_reference_points(mesh: &crate::graph::routing::MeshNetwork) -> Vec<(f64, f64)> {
    let active: Vec<(f64, f64)> = mesh
        .nodes()
        .filter(|n| n.enabled && !n.hidden)
        .map(|n| (n.lat, n.lon))
        .collect();
    if !active.is_empty() {
        return active;
    }
    mesh.nodes().map(|n| (n.lat, n.lon)).collect()
}

fn format_distance_meta(
    result: &SearchResult,
    reference_points: &[(f64, f64)],
    has_nodes: bool,
    units: UnitSystem,
) -> Option<String> {
    let dist_m = result.nearest_reference_distance_m(reference_points)?;
    if matches!(result, SearchResult::Node(_)) {
        return None;
    }
    if matches!(result, SearchResult::County(_)) && dist_m <= 1.0 && has_nodes {
        return Some("In network area".to_string());
    }
    Some(format!("{} away", units.long_distance(dist_m)))
}

impl RidgeCastApp {
    pub(crate) fn open_find(&mut self, scope: Option<FindScope>) {
        if let Some(scope) = scope {
            self.select_find_scope(scope);
        }
        self.amateur.show_search_window = true;
        self.amateur.focus_search = true;
    }

    fn select_find_scope(&mut self, scope: FindScope) {
        if self.amateur.find_scope != scope {
            self.peak_search.cancel_navigation();
            self.amateur.find_scope = scope;
            self.amateur.focus_search = true;
            self.amateur.search_allow_automatic_jump = false;
            self.amateur.search_page = 0;
            if !self.amateur.search_in_flight {
                self.amateur.search_submission = None;
            }
        }
    }

    pub(crate) fn show_find_window(&mut self, ctx: &egui::Context) {
        let network_stamp = (
            self.network_document.epoch,
            self.network_document.authored_revision(),
        );
        if self
            .amateur
            .search_network_stamp
            .is_some_and(|stamp| stamp != network_stamp)
        {
            self.amateur.search_network_stamp = None;
            self.amateur.search_submission = None;
            self.amateur.clear_search_matches();
        }
        if !self.amateur.show_search_window {
            self.amateur.search_just_completed = false;
            return;
        }

        // Refresh cached network-node reference points off the UI thread whenever the network changes.
        self.amateur
            .ensure_reference_points(ctx, &self.mesh, network_stamp);

        // Close on Escape when no popup/context menu is active.
        if !egui::Popup::is_any_open(ctx)
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.amateur.show_search_window = false;
            self.amateur.search_allow_automatic_jump = false;
            self.peak_search.cancel_navigation();
            return;
        }

        let mut open = self.amateur.show_search_window;
        let mut selected = None;
        let mut close_after_select = false;
        window_layout::fit_to_contents(
            egui::Window::new("Find")
                .id(egui::Id::new("Search"))
                .open(&mut open)
                .default_width(470.0)
                .min_width(380.0),
            ctx,
        )
        .show(ctx, |ui| {
            let outcome = self.show_find_contents(ui, network_stamp);
            selected = outcome.0;
            close_after_select = outcome.1;
        });

        self.amateur.show_search_window = open && !close_after_select;
        if !self.amateur.show_search_window {
            self.peak_search.cancel_navigation();
        }
        if !open {
            self.amateur.search_allow_automatic_jump = false;
            if !self.amateur.search_in_flight {
                self.amateur.search_submission = None;
            }
        }
        let automatic = self
            .amateur
            .take_automatic_find_result(open && !close_after_select && selected.is_none());
        if let Some(result) = selected.filter(|_| open).or(automatic) {
            self.show_search_match(ctx, result);
        }
    }

    fn show_find_contents(
        &mut self,
        ui: &mut egui::Ui,
        network_stamp: node_search::Stamp,
    ) -> (Option<SearchResult>, bool) {
        let edit_nodes = self.can_edit_shared_nodes();
        let search_busy = self.amateur.search_in_flight || self.amateur.search_submission.is_some();
        let mut search_requested = false;
        let mut show_match: Option<SearchResult> = None;
        let mut close_window = false;
        let mut add_node_from_search: Option<crate::graph::models::NodeProfile> = None;
        let mut selected_node_jump: Option<crate::graph::models::NodeProfile> = None;
        let mut clear_county_outline = false;

        let form_id = ui.id();
        let primary_id = form_id.with("find_primary_input");
        let fcc_loc_id = form_id.with("find_fcc_location");
        let focus_requested = std::mem::take(&mut self.amateur.focus_search);
        let map_center = current_map_center(self);
        let ref_points = self.amateur.ref_points_cache.clone();
        let has_nodes = !ref_points.is_empty();
        let scope = self.amateur.find_scope;

        // 1. Primary search bar row (Search + Clear stay pinned right; input fills remaining width).
        let can_search = !self.amateur.find_input.trim().is_empty() && !search_busy;
        let can_clear = !self.amateur.find_input.is_empty()
            || !self.amateur.fcc_location_filter.is_empty()
            || !self.amateur.search_matches.is_empty();
        let button_padding_x = ui.spacing().button_padding.x * 2.0;
        let search_btn_w = ui.fonts_mut(|f| {
            f.layout_no_wrap(
                "Search".to_owned(),
                egui::TextStyle::Button.resolve(ui.style()),
                egui::Color32::WHITE,
            )
            .size()
            .x
        }) + button_padding_x;
        let clear_btn_w = ui.fonts_mut(|f| {
            f.layout_no_wrap(
                "Clear".to_owned(),
                egui::TextStyle::Button.resolve(ui.style()),
                egui::Color32::WHITE,
            )
            .size()
            .x
        }) + button_padding_x;
        let item_spacing_x = ui.spacing().item_spacing.x;
        let input_width =
            (ui.available_width() - search_btn_w - clear_btn_w - item_spacing_x * 2.0).max(160.0);

        let mut enter_pressed = false;
        let mut primary_changed = false;
        let mut primary_response = None;
        ui.horizontal(|ui| {
            let input_resp = ui
                .add(
                    egui::TextEdit::singleline(&mut self.amateur.find_input)
                        .id(primary_id)
                        .hint_text(scope.hint_text())
                        .desired_width(input_width)
                        .margin(egui::Margin::symmetric(8, 4))
                        .char_limit(240),
                )
                .on_hover_text(scope.tooltip());
            if focus_requested {
                app_ui::focus_and_select_text(
                    &input_resp,
                    self.amateur.find_input.chars().count(),
                );
            }
            if input_resp.changed() {
                primary_changed = true;
            }
            if input_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                enter_pressed = true;
                search_requested = true;
            }
            primary_response = Some(input_resp);

            if ui
                .add_enabled(can_search, egui::Button::new("Search"))
                .on_hover_text(
                    "Run search. Auto routes coordinates, callsigns, peaks, counties, or single-line addresses and nodes.",
                )
                .on_disabled_hover_text(if search_busy {
                    "A search is already running."
                } else {
                    "Enter a search term to search."
                })
                .clicked()
            {
                search_requested = true;
            }
            if ui
                .add_enabled(can_clear, egui::Button::new("Clear"))
                .on_hover_text("Clear the search text, filter, and results.")
                .on_disabled_hover_text("Nothing to clear.")
                .clicked()
            {
                self.amateur.find_input.clear();
                self.amateur.fcc_location_filter.clear();
                self.amateur.search_submission = None;
                self.amateur.clear_search_matches();
                self.peak_search.clear();
                self.amateur.focus_search = true;
                search_requested = false;
                ui.ctx().request_repaint();
            }
        });

        ui.add_space(4.0);

        // 2. Compact scope selector pills.
        let mut next_scope = scope;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
            for candidate in FindScope::ALL {
                if ui
                    .add(app_ui::selection_button(
                        scope == candidate,
                        candidate.label(),
                    ))
                    .on_hover_text(candidate.tooltip())
                    .clicked()
                {
                    next_scope = candidate;
                }
            }
        });
        if next_scope != scope {
            self.select_find_scope(next_scope);
        }
        let scope = self.amateur.find_scope;

        // 3. Optional single-line FCC location filter (only shown in FCC scope).
        if scope == FindScope::Amateur {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let lbl = ui.label("Location:");
                let resp = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.amateur.fcc_location_filter)
                            .id(fcc_loc_id)
                            .hint_text("Optional: city, state, ZIP, or street")
                            .desired_width(ui.available_width())
                            .margin(egui::Margin::symmetric(8, 4))
                            .char_limit(180),
                    )
                    .labelled_by(lbl.id)
                    .on_hover_text(
                        "Optionally narrow FCC license matches by street, city, state, or ZIP in one field.",
                    );
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    search_requested = true;
                }
            });
        }

        // 4. Contextual detection / status strip.
        ui.add_space(4.0);
        let trimmed_input = self.amateur.find_input.trim().to_string();
        let auto_intent = (scope == FindScope::Auto)
            .then(|| amateur::classify_omni_query(&trimmed_input))
            .flatten();
        if let Some(intent) = &auto_intent {
            show_detected_intent(ui, intent);
        } else if trimmed_input.is_empty() {
            ui.small(
                egui::RichText::new(scope.idle_helper()).color(secondary_text_color(ui.visuals())),
            );
        }

        // Active county outline banner.
        if let Some(county) = self.amateur.highlighted_county.clone() {
            ui.add_space(4.0);
            let bg = if ui.visuals().dark_mode {
                egui::Color32::from_rgba_unmultiplied(12, 74, 110, 120)
            } else {
                egui::Color32::from_rgba_unmultiplied(224, 242, 254, 220)
            };
            egui::Frame::NONE
                .fill(bg)
                .stroke(egui::Stroke::new(1.0, SKY_ACCENT))
                .corner_radius(5.0)
                .inner_margin(egui::Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let label = if county.state_code.is_empty() {
                            format!("Outlining {}", county.name)
                        } else {
                            format!("Outlining {}, {}", county.name, county.state_code)
                        };
                        ui.label(egui::RichText::new(label).strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button("Clear outline")
                                .on_hover_text(
                                    "Remove the highlighted county boundary from the map.",
                                )
                                .clicked()
                            {
                                clear_county_outline = true;
                            }
                        });
                    });
                });
        }
        if clear_county_outline {
            self.amateur.highlighted_county = None;
        }

        let current_key = self.amateur.current_find_submission();
        let results_match_current = self.amateur.search_result_key.as_ref() == Some(&current_key);
        let has_body_content = !trimmed_input.is_empty()
            || search_busy
            || (results_match_current
                && (!self.amateur.search_matches.is_empty()
                    || self.amateur.search_error.is_some()));

        if has_body_content {
            ui.add_space(4.0);
            ui.separator();
        }

        // Update background node matching for Auto (when not pure coordinates) and Nodes scope.
        let want_node_live = !trimmed_input.is_empty()
            && (scope == FindScope::Nodes
                || (scope == FindScope::Auto
                    && !matches!(auto_intent, Some(OmniIntent::Coordinates { .. }))));
        if want_node_live {
            self.amateur
                .node_search
                .update(ui.ctx(), &self.mesh, network_stamp, &trimmed_input);
        }

        // Update live peak matching in Peaks scope.
        if scope == FindScope::Peaks {
            if primary_changed {
                self.peak_search.cancel_navigation();
            }
            self.peak_search.update(
                ui.ctx(),
                &trimmed_input,
                map_center,
                network_stamp,
                ref_points.clone(),
            );
            // A submission can precede the worker reply. Poll the pending
            // navigation on later frames without submitting it again.
            if let Some(peak) = self.peak_search.activate_nearest(
                map_center,
                network_stamp,
                has_nodes,
                enter_pressed || search_requested,
            ) {
                show_match = Some(SearchResult::Peak(peak));
                close_window = true;
            }
        }

        // 5. Scrollable results body with pinned pagination footer when multi-page.
        let units = self.unit_system;
        let mut page = self.amateur.search_page;
        let footer_page_count = if scope == FindScope::Peaks {
            match self.peak_search.view(map_center, network_stamp, has_nodes) {
                peak_search::PeakSearchView::Ready { matches, .. } => {
                    matches.len().div_ceil(RESULTS_PER_PAGE)
                }
                _ => 0,
            }
        } else if scope != FindScope::Nodes && results_match_current {
            self.amateur.search_matches.len().div_ceil(RESULTS_PER_PAGE)
        } else {
            0
        };
        if footer_page_count > 0 {
            page = page.min(footer_page_count.saturating_sub(1));
        }
        let mut body_fn = |ui: &mut egui::Ui, page_val: usize| {
            // Live Peaks scope view (uses identical unified card design).
            if scope == FindScope::Peaks {
                match self.peak_search.view(map_center, network_stamp, has_nodes) {
                    peak_search::PeakSearchView::Idle => {}
                    peak_search::PeakSearchView::Searching => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.small("Searching peaks…");
                        });
                    }
                    peak_search::PeakSearchView::Error(error) => {
                        ui.label("The bundled peak catalog could not be read.")
                            .on_hover_text(error);
                    }
                    peak_search::PeakSearchView::Ready {
                        matches,
                        has_nodes: reply_has_nodes,
                        current,
                    } => {
                        if matches.is_empty() {
                            ui.small("No matching peaks.");
                        } else {
                            let noun = if matches.len() == 1 { "peak" } else { "peaks" };
                            let order = if !current {
                                "updating distances…"
                            } else if reply_has_nodes {
                                "nearest to network nodes first"
                            } else {
                                "nearest to map center first"
                            };
                            ui.small(
                                egui::RichText::new(format!("{} {noun} · {order}", matches.len()))
                                    .color(secondary_text_color(ui.visuals())),
                            );
                            ui.add_space(4.0);
                            let display_ref: Vec<(f64, f64)> = if reply_has_nodes {
                                ref_points.to_vec()
                            } else {
                                vec![(map_center.y(), map_center.x())]
                            };
                            for hit in matches
                                .chunks(RESULTS_PER_PAGE)
                                .nth(page_val)
                                .into_iter()
                                .flatten()
                            {
                                let result = SearchResult::Peak(hit.peak.to_peak_match());
                                let action = render_result_card(
                                    ui,
                                    &result,
                                    &display_ref,
                                    reply_has_nodes,
                                    units,
                                    edit_nodes,
                                    self.coverage_settings.hex_resolution_m,
                                    self.coverage_settings.angular_resolution_deg,
                                    "",
                                );
                                if let Some(jump) = action.show {
                                    show_match = Some(jump);
                                    close_window = true;
                                }
                                if let Some(node) = action.create_node {
                                    add_node_from_search = Some(node);
                                }
                            }
                        }
                    }
                }
                return;
            }

            // Live node suggestions (for Nodes scope or Auto before/above submitted matches).
            if want_node_live
                && let Some(suggestions) = self
                    .amateur
                    .node_search
                    .matching(network_stamp, &trimmed_input)
                && !suggestions.ids.is_empty()
            {
                let limit = if scope == FindScope::Nodes {
                    MAX_RESULTS
                } else {
                    5
                };
                if scope == FindScope::Auto {
                    ui.small(
                        egui::RichText::new("Matching network nodes")
                            .color(secondary_text_color(ui.visuals())),
                    );
                    ui.add_space(2.0);
                } else {
                    let noun = if suggestions.ids.len() == 1 {
                        "node"
                    } else {
                        "nodes"
                    };
                    ui.small(
                        egui::RichText::new(format!("{} {noun}", suggestions.ids.len()))
                            .color(secondary_text_color(ui.visuals())),
                    );
                    ui.add_space(2.0);
                }
                for node in suggestions
                    .ids
                    .iter()
                    .take(limit)
                    .filter_map(|&id| self.mesh.get_node(id))
                {
                    let node_result = SearchResult::Node(amateur::NodeMatch {
                        id: node.id,
                        name: node.name.clone(),
                        shortname: node.shortname.clone(),
                        lat: node.lat,
                        lon: node.lon,
                    });
                    let action = render_result_card(
                        ui,
                        &node_result,
                        &[],
                        false,
                        units,
                        edit_nodes,
                        self.coverage_settings.hex_resolution_m,
                        self.coverage_settings.angular_resolution_deg,
                        "",
                    );
                    if action.show.is_some() {
                        selected_node_jump = Some(node.clone());
                    }
                    if let Some(new_node) = action.create_node {
                        add_node_from_search = Some(new_node);
                    }
                }
                if scope == FindScope::Auto && (search_busy || results_match_current) {
                    ui.add_space(4.0);
                }
            } else if scope == FindScope::Nodes && !trimmed_input.is_empty() {
                ui.small("No matching network nodes.");
            }

            if scope == FindScope::Nodes {
                return;
            }

            // Worker status & errors for Auto, FCC, Counties, Address.
            if search_busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.small("Searching…");
                });
            }
            if results_match_current && self.amateur.search_geocoding {
                if download_tracker::control_state() == DownloadControlState::Paused {
                    ui.small("FCC address lookup waiting for downloads to resume.");
                } else {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.small("Looking up FCC license addresses…");
                    });
                }
            }
            let error = self
                .amateur
                .search_error
                .as_ref()
                .filter(|_| results_match_current);
            if let Some(error) = error {
                ui.colored_label(egui::Color32::from_rgb(230, 100, 80), error);
            }

            let matches = if results_match_current {
                self.amateur.search_matches.as_slice()
            } else {
                &[]
            };
            if !search_busy && matches.is_empty() && error.is_none() && !trimmed_input.is_empty() {
                ui.small(
                    egui::RichText::new("Press Enter or click Search to see matches.")
                        .color(secondary_text_color(ui.visuals())),
                );
            }

            if !matches.is_empty() {
                let count = matches.len();
                let noun = if count == 1 { "result" } else { "results" };
                let order = if count <= 1 {
                    ""
                } else if self.amateur.search_result_has_nodes {
                    " · nearest to network nodes first"
                } else {
                    " · nearest to map center first"
                };
                ui.small(
                    egui::RichText::new(format!("{count} {noun}{order}"))
                        .color(secondary_text_color(ui.visuals())),
                );
                ui.add_space(4.0);
                ui.push_id("search_results", |ui| {
                    for result in matches
                        .chunks(RESULTS_PER_PAGE)
                        .nth(page_val)
                        .into_iter()
                        .flatten()
                    {
                        let action = render_result_card(
                            ui,
                            result,
                            &self.amateur.search_result_ref_points,
                            self.amateur.search_result_has_nodes,
                            units,
                            edit_nodes,
                            self.coverage_settings.hex_resolution_m,
                            self.coverage_settings.angular_resolution_deg,
                            self.amateur.find_result_location_hint(result),
                        );
                        if let Some(jump) = action.show {
                            show_match = Some(jump);
                        }
                        if let Some(node) = action.create_node {
                            add_node_from_search = Some(node);
                        }
                    }
                });
            }
        };

        if has_body_content {
            let current_page = page;
            if footer_page_count > 1 {
                window_layout::scrolling_body_with_footer(
                    ui,
                    |ui| body_fn(ui, current_page),
                    |ui| {
                        ui.separator();
                        render_pagination(ui, &mut page, footer_page_count);
                    },
                );
            } else {
                window_layout::scrolling_body(ui, |ui| body_fn(ui, current_page));
            }
        }
        self.amateur.search_page = page;

        // Keep focus in the primary input if Enter in Peaks didn't resolve a jump yet.
        if scope == FindScope::Peaks
            && enter_pressed
            && show_match.is_none()
            && let Some(resp) = primary_response
        {
            resp.request_focus();
        }

        // Handle node creation from context menu.
        if let Some(mut node) = add_node_from_search
            && self.can_edit_shared_nodes()
        {
            let id = if self.is_online_network() {
                self.allocate_node_id_for_edit()
            } else {
                Some(node.id)
            };
            if let Some(id) = id {
                node.id = id;
                self.mesh.add_node(node.clone());
                self.push_command(crate::app::NetworkCommand::NodeAdded(node));
                self.save_network();
                self.trigger_recalculation(ui.ctx(), Some(id));
            }
        }

        // Handle Enter in Nodes scope (exact or first live suggestion).
        if scope == FindScope::Nodes
            && search_requested
            && selected_node_jump.is_none()
            && let Some(matches) = self
                .amateur
                .node_search
                .matching(network_stamp, &trimmed_input)
            && let Some(id) = matches.exact.or_else(|| matches.ids.first().copied())
            && let Some(node) = self.mesh.get_node(id)
        {
            selected_node_jump = Some(node.clone());
        }

        // Submit background search for Auto, FCC, Counties, Address.
        if self
            .amateur
            .search_submission
            .as_ref()
            .is_some_and(|key| key != &current_key)
            || (self.amateur.search_geocoding && !results_match_current)
        {
            self.amateur.search_allow_automatic_jump = false;
        }
        if !scope.is_live_scope() && search_requested && !search_busy && !trimmed_input.is_empty() {
            let include_nodes = scope == FindScope::Auto
                && matches!(
                    amateur::classify_omni_query(&trimmed_input),
                    Some(OmniIntent::Address { .. })
                );
            self.amateur.search_network_stamp = include_nodes.then_some(network_stamp);
            self.amateur.search_submission = Some(current_key.clone());
            self.amateur.clear_search_matches();
            self.amateur.search_allow_automatic_jump = true;
        }

        if !self.amateur.search_in_flight
            && let Some(submission) = self.amateur.search_submission.clone()
        {
            if submission != current_key {
                self.amateur.search_submission = None;
            } else {
                let is_address_omni = submission.scope == FindScope::Auto
                    && matches!(
                        amateur::classify_omni_query(&submission.input),
                        Some(OmniIntent::Address { .. })
                    );
                let node_matches = is_address_omni
                    .then(|| {
                        self.amateur
                            .node_search
                            .matching(network_stamp, submission.input.trim())
                            .cloned()
                    })
                    .flatten();
                if !is_address_omni || node_matches.is_some() {
                    if is_address_omni
                        && selected_node_jump.is_none()
                        && self.amateur.search_allow_automatic_jump
                        && let Some(id) = node_matches.as_ref().and_then(|m| m.exact)
                        && let Some(node) = self.mesh.get_node(id)
                    {
                        selected_node_jump = Some(node.clone());
                    }
                    let nodes_payload =
                        node_matches.map(|matches| (matches, self.mesh.node_list_source()));
                    let ref_source = self.mesh.node_list_source();
                    self.amateur.spawn_search(
                        submission,
                        nodes_payload,
                        ref_source,
                        map_center,
                        ui.ctx().clone(),
                    );
                }
            }
        }

        let jump = show_match.or_else(|| {
            selected_node_jump.map(|node| {
                SearchResult::Node(amateur::NodeMatch {
                    id: node.id,
                    name: node.name,
                    shortname: node.shortname,
                    lat: node.lat,
                    lon: node.lon,
                })
            })
        });
        (jump, close_window)
    }

    fn nearest_other_node_distance_m(
        &self,
        _node_id: crate::graph::models::NodeId,
        lat: f64,
        lon: f64,
    ) -> Option<f64> {
        self.amateur
            .ref_points_cache
            .iter()
            .filter_map(|&(plat, plon)| {
                let d = crate::engine::terrain::haversine_distance_m(lat, lon, plat, plon);
                (d > 1.0).then_some(d)
            })
            .min_by(f64::total_cmp)
    }

    fn show_search_match(&mut self, ctx: &egui::Context, result: SearchResult) {
        self.amateur.highlighted_find_point = None;
        match result {
            SearchResult::Ham(ham) => {
                if let Some(license) = ham.as_geocoded_license() {
                    if self.effective_show_amateur_overlay() {
                        match license.status.as_str() {
                            "A" => self.amateur.filter.active = true,
                            "E" => self.amateur.filter.expired = true,
                            "C" => self.amateur.filter.canceled = true,
                            "T" => self.amateur.filter.terminated = true,
                            _ => {}
                        }
                        match license.operator_class.as_str() {
                            "T" => self.amateur.filter.technician = true,
                            "G" => self.amateur.filter.general = true,
                            "E" => self.amateur.filter.extra = true,
                            "A" => self.amateur.filter.advanced = true,
                            "N" => self.amateur.filter.novice = true,
                            "P" => self.amateur.filter.technician_plus = true,
                            "" => self.amateur.filter.no_class = true,
                            _ => {}
                        }
                        self.amateur.filter.recently_licensed_only = false;
                        self.amateur.selected.clear();
                        self.amateur
                            .selected
                            .insert(license.uls_id, license.clone());
                        self.amateur.candidate_links.clear();
                        self.amateur.filters_changed();
                    }
                    self.amateur.highlight_find_point(
                        license.lat,
                        license.lon,
                        format!("{} · approx.", license.callsign),
                        Some(license.uls_id),
                    );
                    let zoom = amateur::ham_zoom_for_quality(&ham.location_quality);
                    self.apply_map_view(MapViewCommand::Center {
                        position: Position::new(license.lon, license.lat),
                        zoom: Some(zoom),
                    });
                    self.save_map_settings();
                    ctx.request_repaint();
                }
            }
            SearchResult::Location(loc) => {
                let zoom = amateur::location_zoom_for_result(&loc);
                self.amateur
                    .highlight_find_point(loc.lat, loc.lon, loc.label, None);
                self.apply_map_view(MapViewCommand::Center {
                    position: Position::new(loc.lon, loc.lat),
                    zoom: Some(zoom),
                });
                self.save_map_settings();
                ctx.request_repaint();
            }
            SearchResult::Node(node) => {
                if self.mesh.get_node(node.id).is_some() {
                    self.selection.selected_nodes.clear();
                    self.selection.selected_nodes.insert(node.id);
                } else {
                    self.amateur
                        .highlight_find_point(node.lat, node.lon, node.name, None);
                }
                let nearest = self.nearest_other_node_distance_m(node.id, node.lat, node.lon);
                let zoom = amateur::node_zoom(nearest);
                self.apply_map_view(MapViewCommand::Center {
                    position: Position::new(node.lon, node.lat),
                    zoom: Some(zoom),
                });
                self.save_map_settings();
                ctx.request_repaint();
            }
            SearchResult::Peak(peak) => {
                let zoom = amateur::peak_zoom_for_elevation(peak.elevation_m);
                self.amateur
                    .highlight_find_point(peak.lat, peak.lon, peak.name, None);
                self.apply_map_view(MapViewCommand::Center {
                    position: Position::new(peak.lon, peak.lat),
                    zoom: Some(zoom),
                });
                self.save_map_settings();
                ctx.request_repaint();
            }
            SearchResult::County(county) => {
                let (min_lon, max_lon, min_lat, max_lat) = (
                    county.min_lon,
                    county.max_lon,
                    county.min_lat,
                    county.max_lat,
                );
                self.amateur.highlighted_county = Some(Arc::new(county));
                self.fit_bounds(min_lon, max_lon, min_lat, max_lat);
                self.save_map_settings();
                ctx.request_repaint();
            }
        }
    }
}

fn show_detected_intent(ui: &mut egui::Ui, intent: &OmniIntent) {
    let (badge, detail) = match intent {
        OmniIntent::Coordinates { lat, lon, .. } => {
            (BadgeKind::Coords, format!("{lat:.5}, {lon:.5}"))
        }
        OmniIntent::Callsign { base_callsign, .. } => (
            BadgeKind::Ham,
            format!("Amateur license lookup ({base_callsign})"),
        ),
        OmniIntent::County { name, state_code } => {
            let label = match state_code {
                Some(st) => format!("{name} County, {st} + map outline"),
                None => format!("{name} County + map outline"),
            };
            (BadgeKind::County, label)
        }
        OmniIntent::Mountain { state_filter, .. } => {
            let label = match state_filter {
                Some(st) => format!("Offline U.S. summit lookup ({st})"),
                None => "Offline U.S. summit lookup".to_string(),
            };
            (BadgeKind::Peak, label)
        }
        OmniIntent::Address { .. } => (
            BadgeKind::Address,
            "Network nodes & single-line address lookup".to_string(),
        ),
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let muted = secondary_text_color(ui.visuals());
        ui.small(egui::RichText::new("Detected").color(muted));
        paint_badge(ui, badge);
        ui.small(egui::RichText::new(detail).color(muted));
    });
}

struct CardAction {
    show: Option<SearchResult>,
    create_node: Option<crate::graph::models::NodeProfile>,
}

#[allow(clippy::too_many_arguments)]
fn render_result_card(
    ui: &mut egui::Ui,
    result: &SearchResult,
    reference_points: &[(f64, f64)],
    has_nodes: bool,
    units: UnitSystem,
    edit_nodes: bool,
    hex_resolution_m: f64,
    angular_resolution_deg: f64,
    location_hint: &'static str,
) -> CardAction {
    let mut action = CardAction {
        show: None,
        create_node: None,
    };
    let (badge, title, subtitle, extra_line, action_label, can_show, tooltip) = match result {
        SearchResult::Ham(h) => {
            let status_class = format!("{} · {}", h.status_label(), h.class_label());
            let mut sub = status_class;
            if !h.entity_name.trim().is_empty() {
                sub = format!("{} · {}", h.entity_name.trim(), sub);
            }
            let addr = h.display_address();
            let ok = h.lat.is_some() && h.lon.is_some();
            let extra = if ok {
                let location = super::license_location_summary(&h.location_quality);
                Some(if addr.is_empty() {
                    location.to_owned()
                } else {
                    format!("{location} · {addr}")
                })
            } else {
                (!addr.is_empty()).then_some(addr)
            };
            (
                BadgeKind::Ham,
                h.callsign.clone(),
                sub,
                extra,
                "Show on map",
                ok,
                "Center the map on the approximate mailing address location.",
            )
        }
        SearchResult::Location(l) => (
            badge_for_location(&l.description),
            l.label.clone(),
            l.description.clone(),
            None,
            "Show on map",
            true,
            "Center and zoom the map on this location.",
        ),
        SearchResult::Node(n) => {
            let sub = n
                .shortname
                .as_deref()
                .filter(|s| !s.is_empty())
                .map_or_else(|| "Network node".to_string(), |s| format!("Shortname: {s}"));
            (
                BadgeKind::Node,
                n.name.clone(),
                sub,
                None,
                "Show on map",
                true,
                "Select and jump to this network node.",
            )
        }
        SearchResult::Peak(p) => {
            let location = if p.county.is_empty() {
                p.state.clone()
            } else {
                format!("{}, {}", p.county, p.state)
            };
            let elev = p.elevation_m.map_or_else(
                || "Elevation unavailable".to_string(),
                |m| {
                    format!(
                        "≈{:.0} {}",
                        units.height_unit(f64::from(m)),
                        units.short_unit()
                    )
                },
            );
            (
                BadgeKind::Peak,
                p.name.clone(),
                format!("{location} · {elev}"),
                None,
                "Show on map",
                true,
                "Center and zoom the map on this summit.",
            )
        }
        SearchResult::County(c) => {
            let sub = if c.state_name.is_empty() {
                "U.S. County".to_string()
            } else {
                c.state_name.clone()
            };
            (
                BadgeKind::County,
                if c.state_code.is_empty() {
                    c.name.clone()
                } else {
                    format!("{}, {}", c.name, c.state_code)
                },
                sub,
                None,
                "Outline",
                true,
                "Fit the map to this county and highlight its boundary.",
            )
        }
    };
    let distance_meta = format_distance_meta(result, reference_points, has_nodes, units);

    let frame = egui::Frame::group(ui.style())
        .corner_radius(6.0)
        .inner_margin(egui::Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                paint_badge(ui, badge);
                ui.add(egui::Label::new(egui::RichText::new(&title).strong()).truncate())
                    .on_hover_text(&title);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(can_show, egui::Button::new(action_label))
                        .on_hover_text(tooltip)
                        .on_disabled_hover_text(location_hint)
                        .clicked()
                    {
                        action.show = Some(result.clone());
                    }
                });
            });
            ui.add_space(2.0);
            let has_distance = distance_meta.is_some();
            let meta_line = match distance_meta {
                Some(dist) => format!("{subtitle} · {dist}"),
                None => subtitle,
            };
            let meta_tooltip = if has_distance {
                let ref_note = if has_nodes {
                    "Distance is from the nearest network node."
                } else {
                    "Distance is from the map center."
                };
                format!("{meta_line}\n{ref_note}")
            } else {
                meta_line.clone()
            };
            let muted = secondary_text_color(ui.visuals());
            ui.add(egui::Label::new(egui::RichText::new(&meta_line).color(muted)).truncate())
                .on_hover_text(meta_tooltip);
            if let Some(extra) = extra_line {
                ui.add(
                    egui::Label::new(egui::RichText::new(&extra).small().color(muted)).truncate(),
                )
                .on_hover_text(&extra);
            }
        });

    if let Some((lat, lon)) = result.coords() {
        frame.response.context_menu(|ui| {
            if ui
                .add_enabled(edit_nodes, egui::Button::new("Create Node here"))
                .on_hover_text("Create a planning node at this result location.")
                .on_disabled_hover_text(crate::app::ui::windows::VIEW_ONLY_NETWORK)
                .clicked()
            {
                let name = match result {
                    SearchResult::Ham(h) => h.callsign.clone(),
                    SearchResult::Location(l) => l.label.clone(),
                    SearchResult::Node(n) => format!("{}_copy", n.name),
                    SearchResult::Peak(p) => p.name.clone(),
                    SearchResult::County(c) => c.name.clone(),
                };
                let id =
                    crate::graph::models::deterministic_id(&format!("{name}_{lat:.4}_{lon:.4}"));
                action.create_node = Some(crate::graph::models::NodeProfile {
                    id,
                    name,
                    shortname: None,
                    lat,
                    lon,
                    coverage_range_m: None,
                    coverage_resolution_m: hex_resolution_m,
                    coverage_angular_resolution_deg: angular_resolution_deg,
                    ..Default::default()
                });
                ui.close();
            }
        });
    }
    ui.add_space(3.0);
    action
}

fn render_pagination(ui: &mut egui::Ui, page: &mut usize, page_count: usize) {
    if page_count <= 1 {
        return;
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if ui
            .add_enabled(*page > 0, egui::Button::new("Previous"))
            .on_disabled_hover_text("You are on the first page of results.")
            .on_hover_text("Show the previous page of results.")
            .clicked()
        {
            *page = page.saturating_sub(1);
        }
        ui.small(format!("Page {} of {page_count}", *page + 1));
        if ui
            .add_enabled(*page + 1 < page_count, egui::Button::new("Next"))
            .on_disabled_hover_text("There are no more matching results.")
            .on_hover_text("Show the next page of results.")
            .clicked()
        {
            *page += 1;
        }
    });
}

impl AmateurUiState {
    pub(super) fn current_find_submission(&self) -> FindSubmission {
        FindSubmission {
            scope: self.find_scope,
            input: self.find_input.trim().to_string(),
            fcc_location: if self.find_scope == FindScope::Amateur {
                self.fcc_location_filter.trim().to_string()
            } else {
                String::new()
            },
        }
    }

    fn ensure_reference_points(
        &mut self,
        ctx: &egui::Context,
        mesh: &crate::graph::routing::MeshNetwork,
        stamp: node_search::Stamp,
    ) {
        if self.ref_points_stamp == Some(stamp) || self.ref_points_in_flight == Some(stamp) {
            return;
        }
        self.ref_points_in_flight = Some(stamp);
        let source = mesh.node_list_source();
        let tx = self.event_tx.clone();
        let ctx = ctx.clone();
        rayon::spawn(move || {
            let mesh = source.into_mesh();
            let points: Arc<[(f64, f64)]> = collect_reference_points(&mesh).into();
            let _ = tx.send(HamEvent::ReferencePoints { stamp, points });
            ctx.request_repaint();
        });
    }

    fn take_automatic_find_result(&mut self, open: bool) -> Option<SearchResult> {
        if self.search_geocoding && self.search_matches.len() == 1 {
            return None;
        }
        if !std::mem::take(&mut self.search_just_completed) {
            return None;
        }
        let allow_jump = std::mem::take(&mut self.search_allow_automatic_jump);
        let current = self.current_find_submission();
        if open
            && !self.find_scope.is_live_scope()
            && allow_jump
            && self.search_result_key.as_ref() == Some(&current)
            && let [result] = self.search_matches.as_slice()
            && result.coords().is_some()
        {
            return Some(result.clone());
        }
        None
    }

    fn spawn_search(
        &mut self,
        submission: FindSubmission,
        node_matches: Option<(node_search::Matches, crate::graph::routing::NodeListSource)>,
        ref_source: crate::graph::routing::NodeListSource,
        map_center: Position,
        ctx: egui::Context,
    ) {
        self.search_revision = self.search_revision.wrapping_add(1);
        self.search_in_flight = true;
        self.search_just_completed = false;
        let revision = self.search_revision;
        let path = self.database_path.clone();
        let tx = self.event_tx.clone();
        let submitted_offline = download_tracker::control_state() == DownloadControlState::Offline;
        let generation = download_tracker::cancel_all_generation();

        std::thread::spawn(move || {
            let ref_mesh = ref_source.into_mesh();
            let node_ref_points = collect_reference_points(&ref_mesh);
            let has_network_nodes = !node_ref_points.is_empty();
            let reference_points: Arc<[(f64, f64)]> = if has_network_nodes {
                node_ref_points.into()
            } else {
                Arc::from([(map_center.y(), map_center.x())])
            };

            let mut results = node_matches.map_or_else(Vec::new, |(matches, source)| {
                matches.into_results(&source.into_mesh())
            });

            let run = || -> anyhow::Result<Vec<SearchResult>> {
                match submission.scope {
                    FindScope::Auto => match amateur::classify_omni_query(&submission.input) {
                        Some(OmniIntent::Coordinates { lat, lon, zoom }) => {
                            Ok(vec![SearchResult::Location(amateur::LocationMatch {
                                label: format!("Coordinate: {lat:.5}, {lon:.5}"),
                                description: "Map Coordinates".to_string(),
                                lat,
                                lon,
                                zoom: Some(zoom),
                            })])
                        }
                        Some(OmniIntent::Callsign { base_callsign, .. }) => {
                            let query = amateur::AdvancedSearchQuery {
                                callsign: base_callsign,
                                ..Default::default()
                            };
                            amateur::search_advanced_ranked(
                                &path,
                                &query,
                                MAX_RESULTS,
                                &reference_points,
                            )
                        }
                        Some(OmniIntent::County { name, state_code }) => {
                            let counties = amateur::search_counties(
                                &path,
                                &name,
                                state_code.as_deref(),
                                &reference_points,
                                MAX_RESULTS,
                            )?;
                            Ok(counties.into_iter().map(SearchResult::County).collect())
                        }
                        Some(OmniIntent::Mountain {
                            query,
                            state_filter,
                        }) => {
                            let candidates = peak_search::catalog::find_with_state(
                                &query,
                                state_filter.as_deref(),
                            )
                            .map_err(|e| anyhow::anyhow!("{e}"))?;
                            let ranked = peak_search::catalog::rank_by_points(
                                &candidates,
                                &reference_points,
                                map_center,
                            );
                            Ok(ranked
                                .into_iter()
                                .take(MAX_RESULTS)
                                .map(|m| SearchResult::Peak(m.peak.to_peak_match()))
                                .collect())
                        }
                        Some(OmniIntent::Address { query }) => {
                            let parsed = amateur::parse_single_line_address(&query);
                            amateur::search_advanced_ranked(
                                &path,
                                &parsed,
                                MAX_RESULTS,
                                &reference_points,
                            )
                        }
                        None => Ok(Vec::new()),
                    },
                    FindScope::Amateur => amateur::search_fcc_freeform(
                        &path,
                        &submission.input,
                        &submission.fcc_location,
                        MAX_RESULTS,
                        &reference_points,
                    ),
                    FindScope::Counties => {
                        let Some((name, state_code)) =
                            amateur::parse_explicit_county_query(&submission.input)
                        else {
                            anyhow::bail!(
                                "Enter a U.S. county name, such as King County, WA or Pierce."
                            );
                        };
                        let counties = amateur::search_counties(
                            &path,
                            &name,
                            state_code.as_deref(),
                            &reference_points,
                            MAX_RESULTS,
                        )?;
                        Ok(counties.into_iter().map(SearchResult::County).collect())
                    }
                    FindScope::Address => {
                        let parsed = amateur::parse_single_line_address(&submission.input);
                        amateur::search_advanced_ranked(
                            &path,
                            &parsed,
                            MAX_RESULTS,
                            &reference_points,
                        )
                    }
                    FindScope::Nodes | FindScope::Peaks => Ok(Vec::new()),
                }
            };

            let outcome = download_tracker::with_download_generation(generation, || {
                if submitted_offline {
                    download_tracker::with_cached_downloads_only(run)
                } else {
                    run()
                }
            });

            let error = match outcome {
                Ok(external_results) => {
                    results.extend(external_results);
                    None
                }
                Err(error) => {
                    if results.is_empty() {
                        Some(error.to_string())
                    } else {
                        None
                    }
                }
            };
            let _ = tx.send(HamEvent::SearchResults {
                revision,
                results,
                error,
                reference_points,
                has_network_nodes,
                geocode_generation: (!submitted_offline).then_some(generation),
            });
            ctx.request_repaint();
        });
    }

    pub(super) fn geocode_find_results(&mut self, ctx: &egui::Context, generation: u64) {
        if download_tracker::control_state() == DownloadControlState::Offline {
            return;
        }
        let mut matches: Vec<_> = self
            .search_matches
            .iter()
            .take(AUTO_GEOCODE_RESULTS)
            .filter_map(|result| match result {
                SearchResult::Ham(hit)
                    if result.coords().is_none()
                        && !hit.street.trim().is_empty()
                        && hit.state.trim().len() == 2 =>
                {
                    Some(hit.clone())
                }
                _ => None,
            })
            .collect();
        if matches.is_empty() {
            return;
        }
        self.search_geocode_ids = matches.iter().map(|hit| hit.uls_id).collect();
        self.search_geocoding = true;
        let path = self.database_path.clone();
        let tx = self.event_tx.clone();
        let revision = self.search_revision;
        let ctx = ctx.clone();
        let cancel = Arc::new(AtomicU64::new(1));
        self.search_geocode_cancel = Some(cancel.clone());
        std::thread::spawn(move || {
            let failed = download_tracker::with_task_cancellation(cancel, || {
                amateur::geocode_search_matches(&path, &mut matches, generation).is_err()
            });
            let resolved = matches
                .iter()
                .any(|hit| hit.lat.is_some() && hit.lon.is_some());
            let _ = tx.send(HamEvent::SearchGeocoded {
                revision,
                matches,
                failed,
            });
            ctx.request_repaint();
            if resolved && let Ok(metadata) = amateur::load_metadata(&path) {
                let _ = tx.send(HamEvent::Metadata(metadata));
                ctx.request_repaint();
            }
        });
    }

    fn find_result_location_hint(&self, result: &SearchResult) -> &'static str {
        let SearchResult::Ham(hit) = result else {
            return "";
        };
        if self.search_geocode_ids.contains(&hit.uls_id) && self.search_geocoding {
            return "RidgeCast is looking up this license address.";
        }
        if hit.street.trim().is_empty() || hit.state.trim().len() != 2 {
            return "This license has no usable street address.";
        }
        if download_tracker::control_state() == DownloadControlState::Offline {
            return "Go online and search again to look up an uncached license address.";
        }
        if self.search_geocode_ids.contains(&hit.uls_id) {
            return if self.search_geocode_failed {
                "The address lookup did not finish. Search again to retry."
            } else {
                "No mappable location was found for this license address."
            };
        }
        "Search by this callsign to look up its address. Find checks the first five results automatically."
    }

    fn clear_search_matches(&mut self) {
        self.cancel_find_geocoding();
        let retired = std::mem::take(&mut self.search_matches);
        if retired.len() > 256 {
            rayon::spawn(move || drop(retired));
        }
        self.search_error = None;
        self.search_just_completed = false;
        self.search_allow_automatic_jump = false;
        self.search_result_key = None;
        self.search_result_ref_points = Arc::from([]);
        self.search_result_has_nodes = false;
        self.search_geocode_ids.clear();
        self.search_geocoding = false;
        self.search_geocode_failed = false;
        self.search_page = 0;
    }

    pub(super) fn cancel_find_geocoding(&mut self) {
        if let Some(cancel) = self.search_geocode_cancel.take() {
            cancel.store(0, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amateur::{CountyMatch, HamCallsignMatch, LocationMatch, PeakMatch};

    #[test]
    fn lone_fcc_result_waits_for_geocoding_before_navigating() {
        let root = tempfile::tempdir().unwrap();
        let mut state = AmateurUiState::new(Some(root.path()));
        state
            .event_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        state.find_input = "K1TEST".into();
        state.search_result_key = Some(state.current_find_submission());
        state.search_just_completed = true;
        state.search_allow_automatic_jump = true;
        state.search_geocoding = true;
        let mut hit = HamCallsignMatch {
            uls_id: 1,
            callsign: "K1TEST".into(),
            status: "A".into(),
            operator_class: "G".into(),
            entity_name: "Test License".into(),
            street: "10 Main St".into(),
            city: "Seattle".into(),
            state: "WA".into(),
            zip: "98101".into(),
            lat: None,
            lon: None,
            location_quality: String::new(),
        };
        state.search_matches.push(SearchResult::Ham(hit.clone()));
        assert!(state.take_automatic_find_result(true).is_none());

        hit.lat = Some(47.61);
        hit.lon = Some(-122.33);
        state
            .event_tx
            .send(HamEvent::SearchGeocoded {
                revision: state.search_revision,
                matches: vec![hit],
                failed: false,
            })
            .unwrap();
        state.poll(&egui::Context::default());
        assert_eq!(
            state.take_automatic_find_result(true).unwrap().coords(),
            Some((47.61, -122.33))
        );
        assert!(state.take_automatic_find_result(true).is_none());
    }

    #[test]
    fn find_automatic_navigation_requires_current_visible_search() {
        let root = tempfile::tempdir().unwrap();
        let mut state = AmateurUiState::new(Some(root.path()));
        state.find_input = "Seattle, WA".into();
        let key = state.current_find_submission();
        state.search_result_key = Some(key.clone());
        state.search_matches = vec![SearchResult::Location(LocationMatch {
            label: "Seattle, WA".into(),
            description: "Cached Location".into(),
            lat: 47.6,
            lon: -122.3,
            zoom: Some(16.0),
        })];

        for (open, scope, allowed, matches_draft) in [
            (false, FindScope::Auto, true, true),
            (true, FindScope::Peaks, true, true),
            (true, FindScope::Nodes, true, true),
            (true, FindScope::Auto, false, true),
            (true, FindScope::Auto, true, false),
            (true, FindScope::Auto, true, true),
        ] {
            state.find_scope = scope;
            state.search_just_completed = true;
            state.search_allow_automatic_jump = allowed;
            state.search_result_key = matches_draft.then(|| state.current_find_submission());
            assert_eq!(
                state.take_automatic_find_result(open).is_some(),
                open && !scope.is_live_scope() && allowed && matches_draft
            );
            assert!(!state.search_just_completed);
            assert!(!state.search_allow_automatic_jump);
        }
    }

    #[test]
    fn capture_find_dialog_visual_snapshots() {
        let Ok(out_dir) = std::env::var("RIDGECAST_FIND_SNAPSHOT_DIR") else {
            return;
        };
        let out_dir = std::path::PathBuf::from(out_dir);
        std::fs::create_dir_all(&out_dir).unwrap();

        let width = 560u32;
        let height = 560u32;
        let ppp = 2.0f32;
        let phys_w = (width as f32 * ppp) as u32;
        let phys_h = (height as f32 * ppp) as u32;

        let _hardware = crate::engine::gpu::hardware_test_guard();
        let instance = eframe::wgpu::Instance::new(eframe::wgpu::InstanceDescriptor {
            backends: eframe::wgpu::Backends::all(),
            ..eframe::wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = pollster::block_on(instance.request_adapter(
            &eframe::wgpu::RequestAdapterOptions {
                power_preference: eframe::wgpu::PowerPreference::default(),
                compatible_surface: None,
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            },
        ))
        .or_else(|_| {
            pollster::block_on(
                instance.request_adapter(&eframe::wgpu::RequestAdapterOptions {
                    power_preference: eframe::wgpu::PowerPreference::default(),
                    compatible_surface: None,
                    force_fallback_adapter: true,
                    apply_limit_buckets: false,
                }),
            )
        })
        .expect("wgpu adapter required for snapshot test");
        let (device, queue) =
            pollster::block_on(adapter.request_device(&eframe::wgpu::DeviceDescriptor::default()))
                .expect("wgpu device");
        let format = eframe::wgpu::TextureFormat::Rgba8Unorm;
        let mut renderer = eframe::egui_wgpu::Renderer::new(
            &device,
            format,
            eframe::egui_wgpu::RendererOptions::default(),
        );

        let texture = device.create_texture(&eframe::wgpu::TextureDescriptor {
            label: Some("find_snapshot_target"),
            size: eframe::wgpu::Extent3d {
                width: phys_w,
                height: phys_h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: eframe::wgpu::TextureDimension::D2,
            format,
            usage: eframe::wgpu::TextureUsages::RENDER_ATTACHMENT
                | eframe::wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&eframe::wgpu::TextureViewDescriptor::default());

        let bytes_per_pixel = 4u32;
        let unpadded_bpr = phys_w * bytes_per_pixel;
        let align = eframe::wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let padded_bpr = unpadded_bpr.div_ceil(align) * align;
        let readback = device.create_buffer(&eframe::wgpu::BufferDescriptor {
            label: Some("find_snapshot_readback"),
            size: u64::from(padded_bpr) * u64::from(phys_h),
            usage: eframe::wgpu::BufferUsages::COPY_DST | eframe::wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let sample_county = CountyMatch {
            geoid: "53033".into(),
            name: "King County".into(),
            state_code: "WA".into(),
            state_name: "Washington".into(),
            lat: 47.49,
            lon: -121.83,
            min_lon: -122.54,
            max_lon: -121.06,
            min_lat: 47.08,
            max_lat: 47.78,
            rings: vec![vec![
                (47.08, -122.54),
                (47.78, -122.54),
                (47.78, -121.06),
                (47.08, -121.06),
            ]],
        };

        let mixed_results = vec![
            SearchResult::Peak(PeakMatch {
                name: "Larch Mountain".into(),
                county: "Clark".into(),
                state: "Washington".into(),
                lat: 45.7168,
                lon: -122.2960,
                elevation_m: Some(1066),
            }),
            SearchResult::Ham(HamCallsignMatch {
                uls_id: 1,
                callsign: "K7WIL".into(),
                status: "A".into(),
                operator_class: "E".into(),
                entity_name: "WILSON, ALEX".into(),
                street: "555 233RD AVE NE".into(),
                city: "REDMOND".into(),
                state: "WA".into(),
                zip: "98053".into(),
                lat: Some(47.674),
                lon: Some(-122.029),
                location_quality: "Exact".into(),
            }),
            SearchResult::County(sample_county.clone()),
            SearchResult::Location(LocationMatch {
                label: "47.60620, -122.33210".into(),
                description: "Map Coordinates".into(),
                lat: 47.6062,
                lon: -122.3321,
                zoom: Some(15.5),
            }),
            SearchResult::Location(LocationMatch {
                label: "123 MAIN ST, SEATTLE, WA, 98101".into(),
                description: "Census Geocoder".into(),
                lat: 47.608,
                lon: -122.335,
                zoom: Some(16.0),
            }),
            SearchResult::Node(amateur::NodeMatch {
                id: 7,
                name: "Capitol Peak Relay".into(),
                shortname: Some("CPR".into()),
                lat: 46.9735,
                lon: -123.1369,
            }),
            SearchResult::Location(LocationMatch {
                label: "ZIP Code: 98101".into(),
                description: "Zip Center".into(),
                lat: 47.610,
                lon: -122.334,
                zoom: Some(12.5),
            }),
            SearchResult::Location(LocationMatch {
                label: "State: WA".into(),
                description: "State Center".into(),
                lat: 47.4009,
                lon: -121.4905,
                zoom: Some(7.0),
            }),
            SearchResult::Peak(PeakMatch {
                name: "Mount Rainier".into(),
                county: "Pierce".into(),
                state: "Washington".into(),
                lat: 46.8523,
                lon: -121.7603,
                elevation_m: Some(4392),
            }),
        ];

        let scenarios = vec![
            ("01_auto_empty.png", FindScope::Auto, "", "", None, vec![]),
            (
                "02_auto_results.png",
                FindScope::Auto,
                "Mount Rainier",
                "",
                None,
                mixed_results,
            ),
            (
                "03_county_outlined.png",
                FindScope::Counties,
                "King County, WA",
                "",
                Some(sample_county.clone()),
                vec![SearchResult::County(sample_county)],
            ),
            (
                "04_address_single_field.png",
                FindScope::Address,
                "123 Main St, Seattle, WA 98101",
                "",
                None,
                vec![SearchResult::Location(LocationMatch {
                    label: "123 MAIN ST, SEATTLE, WA, 98101".into(),
                    description: "Census Geocoder".into(),
                    lat: 47.608,
                    lon: -122.335,
                    zoom: Some(16.0),
                })],
            ),
            (
                "05_fcc_scope.png",
                FindScope::Amateur,
                "K7*",
                "Seattle, WA",
                None,
                vec![SearchResult::Ham(HamCallsignMatch {
                    uls_id: 2,
                    callsign: "K7WIL".into(),
                    status: "A".into(),
                    operator_class: "E".into(),
                    entity_name: "WILSON, ALEX".into(),
                    street: "123 MAIN ST".into(),
                    city: "SEATTLE".into(),
                    state: "WA".into(),
                    zip: "98101".into(),
                    lat: Some(47.608),
                    lon: Some(-122.335),
                    location_quality: "Exact".into(),
                })],
            ),
        ];

        let temp_cache = tempfile::tempdir().unwrap();
        let _ = crate::shared_config::TEST_STORAGE.set(temp_cache.path().join("cache"));
        let ref_points: Arc<[(f64, f64)]> = Arc::from([(47.61, -122.33)]);

        for (filename, scope, input, fcc_loc, county, results) in scenarios {
            let ctx = egui::Context::default();
            app_ui::fonts::install(&ctx);
            ctx.set_visuals(egui::Visuals::dark());
            let mut app = RidgeCastApp::prepare_test_desktop(&ctx);
            app.guides.map_guide_auto_show = false;
            app.guides.node_guide_auto_show = false;
            app.guides.site_finder_guide_auto_show = false;
            app.amateur.show_search_window = true;
            app.amateur.find_scope = scope;
            app.amateur.find_input = input.to_string();
            app.amateur.fcc_location_filter = fcc_loc.to_string();
            app.amateur.highlighted_county = county.map(Arc::new);
            app.amateur.search_result_key = Some(app.amateur.current_find_submission());
            app.amateur.search_result_ref_points = ref_points.clone();
            app.amateur.search_result_has_nodes = true;
            app.amateur.search_matches = results;
            app.amateur.ref_points_stamp = Some((
                app.network_document.epoch,
                app.network_document.authored_revision(),
            ));

            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width as f32, height as f32),
                )),
                viewports: std::iter::once((
                    egui::ViewportId::ROOT,
                    egui::ViewportInfo {
                        native_pixels_per_point: Some(ppp),
                        ..Default::default()
                    },
                ))
                .collect(),
                ..Default::default()
            };

            let mut full_output = None;
            for _ in 0..3 {
                let mut output = ctx.run_ui(raw_input.clone(), |ui| {
                    app.show_find_window(ui.ctx());
                });
                for (id, deltas) in &output.textures_delta.set {
                    for delta in deltas {
                        renderer.update_texture(&device, &queue, *id, delta);
                    }
                }
                let free = std::mem::take(&mut output.textures_delta.free);
                output.textures_delta.clear();
                for id in free {
                    renderer.free_texture(&id);
                }
                full_output = Some(output);
            }
            let output = full_output.unwrap();
            let clipped = ctx.tessellate(output.shapes, ppp);
            let screen = eframe::egui_wgpu::ScreenDescriptor {
                size_in_pixels: [phys_w, phys_h],
                pixels_per_point: ppp,
            };
            let mut encoder =
                device.create_command_encoder(&eframe::wgpu::CommandEncoderDescriptor {
                    label: Some("find_snapshot_encoder"),
                });
            renderer.update_buffers(&device, &queue, &mut encoder, &clipped, &screen);
            {
                let pass = encoder.begin_render_pass(&eframe::wgpu::RenderPassDescriptor {
                    label: Some("find_snapshot_pass"),
                    color_attachments: &[Some(eframe::wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: eframe::wgpu::Operations {
                            load: eframe::wgpu::LoadOp::Clear(eframe::wgpu::Color {
                                r: 0.08,
                                g: 0.10,
                                b: 0.13,
                                a: 1.0,
                            }),
                            store: eframe::wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                let mut pass = pass.forget_lifetime();
                renderer.render(&mut pass, &clipped, &screen);
            }
            encoder.copy_texture_to_buffer(
                eframe::wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: eframe::wgpu::Origin3d::ZERO,
                    aspect: eframe::wgpu::TextureAspect::All,
                },
                eframe::wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: eframe::wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(padded_bpr),
                        rows_per_image: Some(phys_h),
                    },
                },
                eframe::wgpu::Extent3d {
                    width: phys_w,
                    height: phys_h,
                    depth_or_array_layers: 1,
                },
            );
            queue.submit(Some(encoder.finish()));

            let slice = readback.slice(..);
            let (tx, rx) = std::sync::mpsc::channel();
            slice.map_async(eframe::wgpu::MapMode::Read, move |res| {
                let _ = tx.send(res);
            });
            crate::map::wait_for_gpu_readback(&device, rx);

            let mapped = slice.get_mapped_range().unwrap();
            let mut img = image::RgbaImage::new(phys_w, phys_h);
            for y in 0..phys_h {
                let src_start = (y * padded_bpr) as usize;
                let dst_start = (y * unpadded_bpr) as usize;
                img.as_mut()[dst_start..dst_start + unpadded_bpr as usize]
                    .copy_from_slice(&mapped[src_start..src_start + unpadded_bpr as usize]);
            }
            drop(mapped);
            readback.unmap();

            img.save(out_dir.join(filename)).unwrap();
        }
    }
}
