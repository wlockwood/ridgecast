//! Map rendering, hit testing, and direct map interactions.
//!
//! Expensive overlays are cached or produced by background jobs. This module
//! consumes those snapshots and keeps per-frame work viewport-bounded.

use eframe::egui;
use std::sync::Arc;
use walkers::{Map, Position};

use crate::analysis::packet_delivery::routes::PacketRoute;
use crate::app::coverage_mesh::{
    CoverageMeshCacheEntry, CoverageMeshFrame, CoverageMeshOrigin, CoverageMeshStyle,
    CoverageMeshView, CoveragePatternGlyph,
};
use crate::app::graph_colors::EffectivePalette;
use crate::app::link_display::{ColorRange, LinkDisplaySettings};
use crate::app::packet_delivery::PacketDeliveryScope;
use crate::app::ui::{clip_line_to_rect, detail_rows, node_tooltip, score_color, snr_color};
use crate::app::{
    LinkViewMode, NetworkCommand, NodeNameView, RidgeCastApp, SiteFinderResult, ViewMode,
};
use crate::graph::models::{NodeId, NodeProfile};

mod site_finder;
pub(crate) use site_finder::*;
mod links;
pub(crate) use links::*;
mod details;
use details::*;
mod packet_overlay;
use packet_overlay::*;
mod map_terrain;
mod node_menu;
mod packet_menu;
pub(super) use node_menu::retarget as retarget_node_menu;
mod point_details;
mod rings;
mod ruler;
pub(crate) use map_terrain::MapTerrainQueries;
pub(crate) use ruler::AnchorPress as RulerAnchorPress;

fn nearest_map_node<'a>(
    nodes: impl Iterator<Item = &'a NodeProfile>,
    projector: &walkers::Projector,
    pointer: egui::Pos2,
    radius: f32,
) -> Option<&'a NodeProfile> {
    let limit = radius * radius;
    nodes
        .filter_map(|node| {
            let center = projector.project(Position::new(node.lon, node.lat));
            let distance = (center - pointer.to_vec2()).length_sq();
            (distance < limit).then_some((node, distance))
        })
        .min_by(|(a, a_dist), (b, b_dist)| a_dist.total_cmp(b_dist).then(a.id.cmp(&b.id)))
        .map(|(node, _)| node)
}

fn paint_residuals(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    projector: &walkers::Projector,
    report: &crate::analysis::field::Comparison,
    pointer: Option<egui::Pos2>,
) {
    let mut nearest = None;
    let mut best = 64.;
    for sample in report.preview() {
        let xy = projector
            .project(Position::new(sample.lon, sample.lat))
            .to_pos2();
        if !rect.contains(xy) {
            continue;
        }
        let color = match sample.residual_db() {
            delta if delta < -3. => egui::Color32::from_rgb(242, 78, 73),
            delta if delta > 3. => egui::Color32::from_rgb(88, 175, 255),
            _ => egui::Color32::from_rgb(81, 221, 113),
        };
        ui.painter().circle_filled(xy, 4., color);
        ui.painter()
            .circle_stroke(xy, 4., egui::Stroke::new(1., egui::Color32::BLACK));
        if let Some(p) = pointer
            && p.distance_sq(xy) < best
        {
            nearest = Some(sample);
            best = p.distance_sq(xy);
        }
    }
    if let Some(s) = nearest {
        show_tooltip_at_pointer(
            ui.ctx(),
            ui.layer_id(),
            egui::Id::new("field_residual"),
            |ui| {
                ui.strong(format!(
                    "From #{} · {}",
                    s.source,
                    report.request.metric.unit()
                ));
                ui.label(format!(
                    "Observed {:.2} · predicted {:.2} · error {:+.2} dB",
                    s.observed,
                    s.predicted,
                    s.residual_db()
                ));
                if let Some(time) = &s.timestamp {
                    ui.label(time);
                }
            },
        );
    }
}

/// Paint latitude-sorted Waev preview stations without making map nodes or
/// intercepting map clicks. Offscreen stations are skipped before drawing.
fn paint_waev_stations(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    projector: &walkers::Projector,
    stations: &[crate::analysis::waev::MapStation],
    hover_pos: Option<egui::Pos2>,
    pointer_over_node: bool,
) {
    let top = projector.unproject(rect.min.to_vec2()).y();
    let bottom = projector.unproject(rect.max.to_vec2()).y();
    let south = top.min(bottom);
    let north = top.max(bottom);
    let first = stations.partition_point(|station| station.lat < south);
    let last = stations.partition_point(|station| station.lat <= north);
    let mut closest: Option<(&crate::analysis::waev::MapStation, f32)> = None;
    for station in &stations[first..last] {
        let point = projector
            .project(Position::new(station.lon, station.lat))
            .to_pos2();
        if !rect.expand(5.0).contains(point) {
            continue;
        }
        ui.painter()
            .circle_filled(point, 4.0, egui::Color32::from_rgb(255, 174, 32));
        ui.painter()
            .circle_stroke(point, 4.0, egui::Stroke::new(1.0, egui::Color32::BLACK));
        if !pointer_over_node && let Some(pointer) = hover_pos {
            let distance = pointer.distance_sq(point);
            if distance < 64.0 && closest.is_none_or(|(_, best)| distance < best) {
                closest = Some((station, distance));
            }
        }
    }
    if let Some((station, _)) = closest {
        show_tooltip_at_pointer(
            ui.ctx(),
            ui.layer_id(),
            egui::Id::new("waev_station_preview"),
            |ui| {
                ui.strong(format!("Waev station {}", station.id));
                ui.label(format!(
                    "{} · {:.5}, {:.5}",
                    if station.role.is_empty() {
                        "unknown role"
                    } else {
                        &station.role
                    },
                    station.lat,
                    station.lon
                ));
                ui.label("Observation preview; not a network node.");
            },
        );
    }
}

/// Where `score` falls between the lowest and highest Site Finder scores shown:
/// 1.0 (green) is the best site, matching the ham-marker legend. A range too
/// narrow to rank gives every node the middle shade.
pub(super) fn site_score_shade(score: f32, min: f32, max: f32) -> f64 {
    if max - min > 0.001 {
        f64::from((score - min) / (max - min)).clamp(0.0, 1.0)
    } else {
        0.5
    }
}

/// Text shapes for coverage pattern glyphs, centered on each position. Laid out here because
/// only the UI thread has the fonts; egui caches the handful of distinct glyph galleys.
fn pattern_glyph_shapes(
    painter: &egui::Painter,
    glyphs: &[CoveragePatternGlyph],
) -> Vec<egui::Shape> {
    let font_id = egui::FontId::monospace(14.0);
    glyphs
        .iter()
        .map(|glyph| {
            let galley = painter.layout_no_wrap(
                glyph.text.to_string(),
                font_id.clone(),
                egui::Color32::WHITE,
            );
            let text_position = glyph.position - galley.rect.center().to_vec2();
            egui::Shape::Text(
                egui::epaint::TextShape::new(text_position, galley, egui::Color32::WHITE)
                    .with_override_text_color(egui::Color32::from_white_alpha(glyph.alpha)),
            )
        })
        .collect()
}

pub(super) fn map_popup_open(ctx: &egui::Context) -> bool {
    // The map draws hover cards before its menu. The pass only knows about
    // popups already drawn, while memory includes a menu from the last frame.
    egui::Popup::is_any_open(ctx) || ctx.any_popup_open()
}

/// Hover card that follows the pointer over map features. Same placement as
/// the `egui::show_tooltip_at_pointer` helper that egui 0.36 removed.
pub(super) fn show_tooltip_at_pointer<R>(
    ctx: &egui::Context,
    parent_layer: egui::LayerId,
    widget_id: egui::Id,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> Option<R> {
    egui::Tooltip::always_open(
        ctx.clone(),
        parent_layer,
        widget_id,
        egui::PopupAnchor::Pointer,
    )
    .gap(12.0)
    .show(add_contents)
    .map(|response| response.inner)
}

pub(super) fn show_rf_coverage_cell(
    ui: &mut egui::Ui,
    cell: &crate::jobs::HexCell,
    missing_terrain_help: &str,
) {
    if cell.unavailable_offline {
        ui.strong("Coverage unavailable: missing terrain");
        ui.label(missing_terrain_help);
    } else if let Some(details) = &cell.best_unit {
        ui.strong(format!(
            "Best Unit: {}",
            rf_coverage_node_label(details, details.winner_index)
        ));
        show_rf_coverage_margin_rows(ui, details, true);
    } else {
        ui.label(format!("Fade Margin: {:.1} dB", cell.snr_db));
    }
}

pub(super) fn rf_coverage_node_label(
    details: &crate::jobs::BestUnitCoverage,
    index: u32,
) -> String {
    details.nodes.get(index as usize).map_or_else(
        || "Unknown node".to_owned(),
        |node| {
            if node.name.trim().is_empty() {
                node.id.to_string()
            } else {
                node.name.clone()
            }
        },
    )
}

pub(super) fn show_rf_coverage_margin_rows(
    ui: &mut egui::Ui,
    details: &crate::jobs::BestUnitCoverage,
    highlight_winner: bool,
) {
    ui.separator();
    ui.label("Reachable selected nodes");
    egui::Grid::new("coverage_hover_margins")
        .num_columns(2)
        .striped(true)
        .show(ui, |ui| {
            for margin in &details.margins {
                let name = rf_coverage_node_label(details, margin.node_index);
                let value = format!("{:.1} dB", margin.fade_margin_db);
                if highlight_winner && margin.node_index == details.winner_index {
                    ui.strong(name);
                    ui.strong(value);
                } else {
                    ui.label(name);
                    ui.label(value);
                }
                ui.end_row();
            }
        });
}

/// Walkers zoom speed for this frame, compensating for frame time on wheel scrolls.
fn map_zoom_speed(input: &egui::InputState) -> f64 {
    const DEFAULT_SPEED: f64 = 2.0;
    if input.zoom_delta() != 1.0
        || input.smooth_scroll_delta.y == 0.0
        || input
            .pointer
            .button_double_clicked(egui::PointerButton::Primary)
        || input
            .pointer
            .button_double_clicked(egui::PointerButton::Secondary)
    {
        return DEFAULT_SPEED;
    }
    // Walkers multiplies wheel scroll by this clamped frame duration before
    // applying zoom_speed. Cancel that duration so an identical wheel event
    // changes zoom equally on a fast frame and a busy frame. Pinch and
    // double-click gestures keep Walkers' normal speed.
    let frame_dt = input
        .stable_dt
        .clamp(input.predicted_dt * 0.5, input.predicted_dt * 2.0);
    if frame_dt > 0.0 && frame_dt.is_finite() && input.predicted_dt.is_finite() {
        DEFAULT_SPEED * f64::from(input.predicted_dt / frame_dt)
    } else {
        DEFAULT_SPEED
    }
}

/// Draws a node that is still waiting on data as a ring around its marker.
///
/// With no known fraction the arc has a fixed length and spins (requesting repaints until the
/// work settles); with a fraction it fills clockwise from the top like a progress ring.
fn draw_busy_donut(
    ui: &egui::Ui,
    center: egui::Pos2,
    radius: f32,
    color: egui::Color32,
    status: crate::app::node_work::NodeWorkStatus,
) {
    use std::f32::consts::TAU;

    let painter = ui.painter();
    let width = 2.5;
    // The hole is what distinguishes it from a settled node at a glance, so the
    // ring sits slightly outside the usual marker radius and leaves the middle
    // empty.
    let ring = radius + 1.0;
    painter.circle_stroke(
        center,
        ring,
        egui::Stroke::new(width, egui::Color32::from_black_alpha(140)),
    );

    let time = ui.input(|i| i.time) as f32;
    // Known progress fills that fraction of the ring; an unknown one shows a
    // fixed arc so the motion still reads as activity rather than as 0%.
    let sweep = match status.fraction {
        Some(fraction) => (fraction.clamp(0.0, 1.0) * TAU).max(0.12 * TAU),
        None => 0.28 * TAU,
    };
    let start = if status.fraction.is_some() {
        -TAU / 4.0
    } else {
        (time * 2.4) % TAU
    };
    let steps = 28;
    let points: Vec<egui::Pos2> = (0..=steps)
        .map(|step| {
            let angle = start + sweep * step as f32 / steps as f32;
            egui::pos2(center.x + ring * angle.cos(), center.y + ring * angle.sin())
        })
        .collect();
    painter.add(egui::Shape::line(points, egui::Stroke::new(width, color)));

    // A pip riding the ring keeps the motion obvious once the arc is nearly
    // closed, which is exactly when a stalled run is easiest to mistake for a
    // finished one.
    let pip = start + sweep;
    painter.circle_filled(
        egui::pos2(center.x + ring * pip.cos(), center.y + ring * pip.sin()),
        width * 0.8,
        egui::Color32::WHITE,
    );

    if status.fraction.is_none() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(33));
    }
}

/// Draws the progress and estimate under a busy node.
fn draw_work_badge(
    ui: &egui::Ui,
    center: egui::Pos2,
    top_offset: f32,
    status: crate::app::node_work::NodeWorkStatus,
) {
    let painter = ui.painter();
    // Fixed-width, and every number in the text is padded to its widest form.
    // The badge is centered on its node, so a string that grows by a character
    // moves both of its edges: in a proportional font a badge counting up
    // through the percentages visibly twitches from side to side.
    let galley = painter.layout_no_wrap(
        status.badge_text(),
        egui::FontId::monospace(10.0),
        egui::Color32::from_rgb(235, 235, 235),
    );
    let rect = egui::Rect::from_center_size(
        egui::pos2(center.x, center.y + top_offset + galley.size().y / 2.0),
        galley.size(),
    );
    painter.rect_filled(
        rect.expand2(egui::vec2(4.0, 2.0)),
        3.0,
        egui::Color32::from_black_alpha(200),
    );
    // A thin progress rule along the bottom of the badge, so the number and the
    // bar cannot disagree.
    if let Some(fraction) = status.fraction {
        let track = rect.expand2(egui::vec2(4.0, 2.0));
        let filled = egui::Rect::from_min_size(
            track.left_bottom() - egui::vec2(0.0, 2.0),
            egui::vec2(track.width() * fraction.clamp(0.0, 1.0), 2.0),
        );
        painter.rect_filled(filled, 1.0, egui::Color32::from_rgb(90, 170, 255));
    }
    painter.galley(rect.left_top(), galley, egui::Color32::WHITE);
}

/// The Best Unit color identifying a node, or `None` when the node has no coverage of its own.
///
/// A finished run's assignments win. `pending_ids` covers the window before the first run
/// finishes: those nodes take palette slots in order so the map is not colorless while the
/// calculation runs. Written as a free function because the map closure captures individual
/// app fields rather than `self`.
pub(super) fn best_unit_node_color(
    assigned: &std::collections::HashMap<crate::graph::models::NodeId, egui::Color32>,
    palette: &[(u8, u8, u8, u8)],
    pending_ids: &[crate::graph::models::NodeId],
    node_id: crate::graph::models::NodeId,
) -> Option<egui::Color32> {
    if let Some(&color) = assigned.get(&node_id) {
        return Some(color);
    }
    let slot = pending_ids.iter().position(|id| *id == node_id)?;
    let (red, green, blue, alpha) = *palette.get(slot % palette.len().max(1))?;
    Some(egui::Color32::from_rgba_unmultiplied(
        red, green, blue, alpha,
    ))
}

/// Checks whether a given 2D screen coordinate is inside a polygon using ray casting.
pub(crate) fn is_point_in_polygon(point: egui::Pos2, polygon: &[egui::Pos2]) -> bool {
    if polygon.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = polygon.len() - 1;
    for i in 0..polygon.len() {
        if (polygon[i].y > point.y) != (polygon[j].y > point.y)
            && point.x
                < (polygon[j].x - polygon[i].x) * (point.y - polygon[i].y)
                    / (polygon[j].y - polygon[i].y)
                    + polygon[i].x
        {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Enforces single-target precedence for map context menus:
/// Node > Link > Site Finder Candidate / Empty Map.
/// Returns `(target_link, target_link_is_preview, capture_site_finder)`.
fn resolve_context_menu_target_precedence(
    target_node: Option<NodeId>,
    hovered_link: Option<(NodeId, NodeId)>,
    hovered_link_is_preview: bool,
    keyboard_menu: bool,
) -> (Option<(NodeId, NodeId)>, bool, bool) {
    if target_node.is_some() {
        (None, false, false)
    } else if !keyboard_menu && hovered_link.is_some() {
        (hovered_link, hovered_link_is_preview, false)
    } else {
        (None, false, true)
    }
}

impl RidgeCastApp {
    /// Both map dimensions use one edit transaction. Permissions can change
    /// between a context menu opening and the user accepting the command.
    pub(super) fn place_map_node(&mut self, ctx: &egui::Context, geo_pos: Position) {
        if self.can_edit_shared_nodes()
            && (-90.0..=90.0).contains(&geo_pos.y())
            && (-180.0..=180.0).contains(&geo_pos.x())
            && let Some(new_id) = self.allocate_node_id_for_edit()
        {
            let new_node = NodeProfile {
                id: new_id,
                name: format!("Node {}", self.mesh.node_count() + 1),
                lat: geo_pos.y(),
                lon: geo_pos.x(),
                coverage_resolution_m: self.coverage_settings.hex_resolution_m,
                coverage_angular_resolution_deg: self.coverage_settings.angular_resolution_deg,
                ..NodeProfile::default()
            };
            self.mesh.add_node(new_node.clone());
            self.selection.selected_nodes.clear();
            self.selection.selected_nodes.insert(new_id);
            self.push_command(NetworkCommand::NodeAdded(new_node));
            self.save_network();
            self.trigger_recalculation(ctx, Some(new_id));
        }
    }

    /// Draws the whole map and handles its pointer interaction, once per frame on the UI thread.
    ///
    /// Layers paint bottom-up: basemap, terrain / land cover / DSM tiles, vector layers, coverage,
    /// Site Finder, ham licenses, links, nodes, range rings, ruler and lasso. Expensive layers come
    /// from caches or background jobs. Inside the map closure the app is borrowed field by field,
    /// so user actions are only recorded as `*_request` locals and applied after the closure.
    pub fn show_map_panel(&mut self, ui: &mut egui::Ui) {
        let node_access = super::windows::NodeMenuAccess {
            edit_nodes: self.can_edit_shared_nodes(),
            edit_catalog: self.can_edit_shared_catalog(),
        };
        super::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::MapViewport),
            || {
                if let Some((source_id, target_id, _)) = self.link_inspection.evaluate_link {
                    self.request_link_profile(source_id, target_id);
                }
                if self
                    .profile
                    .job
                    .as_ref()
                    .is_some_and(|job| !job.is_finished())
                {
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(50));
                }
                if self.map_3d.active() {
                    self.show_map_3d(ui);
                    return;
                }
                let mut recalc_after_drag: Option<(crate::graph::models::NodeId, f64, f64)> = None;
                let mut trigger_preview: bool = false;
                // Set only by a node drag that has left the cell its visible coverage was
                // computed on; unlike `trigger_preview` it never comes from a link preview.
                let mut trigger_coverage_preview: bool = false;
                let mut viewshed_request = None;
                let mut add_node_request: Option<Position> = None;
                let mut map_node_action = None;
                let mut evaluate_link_request: Option<(
                    crate::graph::models::NodeId,
                    crate::graph::models::NodeId,
                )> = None;
                let mut node_menu_request: Option<crate::app::ui::windows::NodeMenuRequest> = None;
                let mut clear_neighbor_filter_request = false;
                let mut best_paths_request = false;
                let mut repeater_path_request = false;
                let mut point_data_check_request = None;
                let mut packet_pick_origin_request: Option<(f64, f64)> = None;
                let mut packet_pick_target_request: Option<(f64, f64)> = None;
                let mut traffic_pick_request = None;
                let mut packet_draw_circle_state_request: Option<
                    crate::app::packet_delivery::PacketMapInteraction,
                > = None;
                let mut packet_draw_circle_finish_request: Option<(f64, f64, f64)> = None;
                let mut packet_center_circle_request: Option<(f64, f64)> = None;
                let mut packet_cancel_interaction_request = false;
                let mut site_results_capsule_action = None;
                let mut site_target_pick_point: Option<(f64, f64)> = None;
                let mut site_target_toggle_node: Option<crate::graph::models::NodeId> = None;
                let mut site_target_cancel_picking = false;
                let mut add_marker_request: Option<Position> = None;
                let mut ruler_start_request: Option<Position> = None;
                let mut ruler_add_request: Option<Position> = None;
                let mut ruler_clear_request = false;
                let mut ruler_profile_refresh = false;

                let mut amateur_marker_request: Option<(crate::amateur::HamMarker, f64)> = None;
                let mut amateur_license_click: Option<(crate::amateur::HamLicense, bool)> = None;
                let mut amateur_lasso_request: Option<(Vec<(f64, f64)>, bool)> = None;
                let mut clear_amateur_selection = false;
                let mut clear_highlighted_county = false;
                let mut clear_highlighted_find_point = false;
                let mut refresh_selected_site = false;
                let advanced = super::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                let missing_terrain_help = super::coverage_terrain::missing_cell_help(
                    self.surface_level(crate::app::UiSurface::MenuBar),
                );
                let show_amateur_overlay = self.effective_show_amateur_overlay();
                let effective_icon_view = self.effective_node_icon_view();
                let traffic_focus =
                    self.packet_delivery.traffic_active() && self.packet_delivery.traffic_focus;
                let effective_link_view_mode = if traffic_focus {
                    LinkViewMode::Hidden
                } else {
                    self.effective_link_view_mode()
                };
                let effective_view_mode = self.effective_view_mode();
                let effective_merge_mode = self.effective_coverage_merge_mode();
                let show_independent_paths = self.effective_show_independent_paths();
                let show_site_finder = self.effective_show_site_finder_overlay();
                let site_results_capsule = super::site_results_capsule::is_visible(
                    show_site_finder,
                    self.site_finder_has_results(),
                )
                .then(|| super::site_results_capsule::CapsuleState {
                    candidate_count: self.site_scan.results.len()
                        + self.site_scan.overlay_results.len(),
                    window_open: self.site_scan.show_site_finder_window,
                    export_ready: self.site_finder_export_ready(),
                    clear_ready: self.site_scan.site_finder_clear_ready(),
                    exporting: self.site_scan.export_rx.is_some(),
                });
                let show_vectors = self.effective_show_vector_overlays();
                let show_land_cover = self.effective_show_land_cover_overlay();
                let show_dsm = self.effective_show_dsm_overlay()
                    && self.radio_settings.propagation_settings.model
                        == crate::engine::propagation::PropagationModel::ItmLongleyRice
                    && self.radio_settings.propagation_settings.itm_dsm.enabled();
                let mut amateur_map_zoom = self.map_manager.memory.zoom();
                let amateur_color_mode = self.amateur.color_mode;
                let amateur_markers = self.amateur.render_markers();
                let amateur_candidate_links = self.amateur.render_links();
                let amateur_view = self.amateur.render_view.update(
                    crate::app::amateur_render::ViewInputs {
                        active: show_amateur_overlay,
                        mode: amateur_color_mode,
                        markers: &amateur_markers,
                        links: &amateur_candidate_links,
                        base: &self.site_scan.results,
                        overlays: &self.site_scan.overlay_results,
                        loaded_revision: self.site_display.render_revision,
                        complete: self.site_scan.progress >= 1.0,
                        query_revision: self.amateur.query_revision(),
                    },
                    ui.ctx(),
                );
                self.maybe_start_visible_ham_site_scores(amateur_view.clone(), ui.ctx().clone());
                let effective_palette =
                    EffectivePalette::resolve(effective_icon_view, effective_merge_mode);
                if effective_palette == EffectivePalette::SiteFinder {
                    self.maybe_start_missing_node_site_scores(ui.ctx().clone());
                }
                let connectivity_scores = self.connectivity_scores(
                    effective_link_view_mode == LinkViewMode::ConnectivityPotential,
                );
                // Main drawing area containing the geographic map.
                egui::CentralPanel::default().show(ui, |ui| {
            let (viewport, basemap_credit) = super::map_3d::viewport_and_credit(
                ui, &self.map_manager, &mut self.map_viewport_size,
            );
            self.map_3d.clear_in_flat_pane(ui, viewport);
            let empty_scores = std::collections::HashMap::new();
            let amateur_loaded_site_scores = amateur_view.as_ref().map_or(&empty_scores, |(_, view)| &view.loaded);
            let amateur_cached_site_scores = &self.amateur.site_score_cache;
            let amateur_failed_site_scores = self.amateur.failed_site_scores();
            let amateur_selected: std::collections::HashSet<i64> = if show_amateur_overlay {
                self.amateur.selected.keys().copied().collect()
            } else {
                std::collections::HashSet::new()
            };
            let amateur_selected_locations: Vec<(f64, f64)> = if show_amateur_overlay {
                self.amateur
                    .selected
                    .values()
                    .map(|license| (license.lat, license.lon))
                    .collect()
            } else {
                Vec::new()
            };
            let show_amateur_callsigns = show_amateur_overlay && self.amateur.show_callsigns;
            let portfolio_preview=self.portfolios.preview();
            let repeater_path_preview = if advanced {
                self.repeater_path.plan.as_ref().map(|plan| plan.points.clone())
            } else {
                None
            };
            // Routes for the independent-paths overlay, once its worker has them. Taken
            // before the field borrows below, which hold the network mutably.
            let independent_paths = if advanced {
                self.graph_display.independent_paths.frame(
                    &self.mesh,
                    &self.network_document,
                    show_independent_paths,
                    &self.selection.selected_node_recency,
                    &self.selection.selected_nodes,
                    ui.ctx(),
                )
            } else {
                None
            };
            let build_preview = self.build_preview();
            let route_preview = self.route_preview();
            let show_route_plan = self.analysis.show_window && self.experimental_enabled();
            let credit_route = show_route_plan
                && self.analysis.route_plan.route(self.network_document.epoch).is_some();
            let packet_context = self.packet_delivery_context();
            let (active_overlay, coverage_cells) = self.coverage_map_layer();
            let coverage_cells = &coverage_cells.clone();
            let packet_route = self.packet_delivery.displayed_route(packet_context);
            let packet_delivery_last_result = self.packet_delivery.current_result(packet_context).cloned();
            // Real-time coverage preview while a node is dragged (see `drag_preview`).
            let drag_cell_m = self.drag_preview_cell_m();
            let drag_has_visible_coverage =
                self.coverage_display.cache_complete && !self.coverage_display.cache.is_empty();
            let refinement_blocker = advanced.then(|| self.site_finder_refinement_blocker()).flatten();
            let route_graph_blocker = self.analysis_link_graph_blocker();
            let field_preview = self.field_log.preview();
            let waev_preview = self.waev_comparison.map_preview();
            let route_plan = &mut self.analysis.route_plan;
            let mesh = &mut self.mesh;
            let map_manager = &mut self.map_manager;
            let terrain_manager = &self.terrain_manager;
            let terrain_queries = &mut self.map_terrain_queries;
            terrain_queries.bind(terrain_manager);
            let selected_nodes = &mut self.selection.selected_nodes;
            let evaluate_link = &mut self.link_inspection.evaluate_link;
            let editing_node = &mut self.node_edit.editing_node;

            let view_mode = &effective_view_mode;
            let node_work = &self.node_work;
            let centrality_cache = &self.graph_display.centrality_cache;
            let hovered_link = &mut self.link_inspection.hovered_link;
            let selected_link = &mut self.link_inspection.selected_link;
            let selected_link_eval = &mut self.link_inspection.selected_link_eval;
            let ruler_points = &mut self.ruler.points;
            let ruler_anchor_press = &mut self.ruler.anchor_press;
            let dragging_node = &mut self.dragging_node;
            let lasso_points = &mut self.lasso_points;
            let packet_overlay_active = active_overlay == crate::app::coverage_workspace::ActiveCoverageOverlay::PacketDelivery;
            let coverage_source = if self.height_study.show_impact {
                crate::app::coverage_hover::Source::Impact
            } else if packet_overlay_active {
                crate::app::coverage_hover::Source::PacketDelivery
            } else if self.coverage_display.processed_coverage_cache.is_some() {
                crate::app::coverage_hover::Source::Processed
            } else {
                crate::app::coverage_hover::Source::Raw
            };
            let coverage_hover = &mut self.coverage_display.hover;
            let coverage_cache = coverage_cells.as_ref();
            let previous_coverage_cache: &[crate::app::HexCell] =
                if self.height_study.show_impact || packet_overlay_active {
                    &[]
                } else {
                    &self.coverage_display.previous_coverage_cache
                };
            let previous_coverage_mesh_cache = &mut self.coverage_display.previous_coverage_mesh_cache;
            let srtm_options = self.layers.srtm_options.clone();
            let land_cover_manager = &self.land_cover_manager;
            let terrain_opacity = if self.layers.show_srtm_options && terrain_manager.has_elevation_sources() {
                self.layers.terrain_opacity
            } else {
                0.0
            };
            let terrain_blend_mode = self.layers.terrain_blend_mode;
            let land_cover_opacity = self.layers.land_cover_opacity;
            let land_cover_blend_mode = self.layers.land_cover_blend_mode;
            let show_srtm = self.layers.show_srtm_options;
            let dsm_opacity = self.layers.dsm_overlay_opacity;
            let dsm_blend_mode = self.layers.dsm_blend_mode;
            let dsm_draw_mode = self.layers.dsm_draw_mode;
            let dsm_source_settings = &self.radio_settings.propagation_settings;
            let vector_overlays = &self.vectors.overlays;
            let vector_render = &mut self.vectors.render;

            // Tile Manager mode draws every tile itself, more boldly and with

            // labels, so the quieter status overlay would only double the ink.
            let tile_manager_active = self.tile_manager.active;
            let show_terrain_status = self.layers.show_terrain_status_overlay && !tile_manager_active;
            let packet_delivery_interaction = self.packet_delivery.map_interaction;
            if packet_delivery_interaction != crate::app::packet_delivery::PacketMapInteraction::None
            {
                self.site_scan.site_workbench.picking_targets = false;
            }
            let site_target_picker_active = self.site_scan.show_site_finder_window
                && self.site_settings.objective
                    == crate::engine::site_assumptions::SiteScoringObjective::TargetPoints
                && self.site_scan.site_workbench.picking_targets
                && packet_delivery_interaction
                    == crate::app::packet_delivery::PacketMapInteraction::None;
            let site_target_count = self.site_scan.site_workbench.targets.len();
            let route_picker_active = show_route_plan && route_plan.picking() && !tile_manager_active
                && packet_delivery_interaction == crate::app::packet_delivery::PacketMapInteraction::None;
            // Another mode banner owns the top-center slot while it is up.
            let site_results_capsule = site_results_capsule.filter(|_| {
                !tile_manager_active
                    && packet_delivery_interaction
                        == crate::app::packet_delivery::PacketMapInteraction::None
                    && !site_target_picker_active
                    && !route_picker_active
            });
            let site_targets_display: Vec<DisplaySiteTarget> = if self.site_scan.show_site_finder_window
                && self.site_settings.objective
                    == crate::engine::site_assumptions::SiteScoringObjective::TargetPoints
            {
                self.site_scan.site_workbench
                    .targets
                    .iter()
                    .enumerate()
                    .filter_map(|(index, target)| match target {
                        crate::app::ui::site_finder_window::SiteTargetSpec::Node(id) => {
                            let node = mesh.get_node(*id)?;
                            Some(DisplaySiteTarget {
                                tag: format!("T{}", index + 1),
                                lat: node.lat,
                                lon: node.lon,
                                is_node: true,
                            })
                        }
                        crate::app::ui::site_finder_window::SiteTargetSpec::MapPoint {
                            lat,
                            lon,
                            ..
                        } => Some(DisplaySiteTarget {
                            tag: format!("T{}", index + 1),
                            lat: *lat,
                            lon: *lon,
                            is_node: false,
                        }),
                    })
                    .collect()
            } else if show_site_finder
                && let Some(saved_tp) = self
                    .site_scan.completed_assumptions
                    .as_ref()
                    .or(self.site_scan.scan_assumptions.as_ref())
                    .and_then(|snapshot| snapshot.target_points.as_ref())
            {
                saved_tp
                    .targets
                    .iter()
                    .enumerate()
                    .map(|(index, target)| DisplaySiteTarget {
                        tag: format!("T{}", index + 1),
                        lat: target.lat,
                        lon: target.lon,
                        is_node: target.source_node_id.is_some(),
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let highlighted_target_links: Option<HighlightedTargetLinks> =
                if show_site_finder
                    && let Some(site) = &self.site_scan.highlighted_site
                    && let Some(target_calc) = &site.target_points
                    && let Some(saved) = self
                        .site_scan.completed_assumptions
                        .as_ref()
                        .or(self.site_scan.scan_assumptions.as_ref())
                    && let Some(saved_tp) = &saved.target_points
                {
                    let origin = crate::app::site_rankings::candidate_position(site);
                    let links = target_calc
                        .targets
                        .iter()
                        .filter_map(|record| {
                            let target = saved_tp.targets.get(record.target_index)?;
                            Some((target.lat, target.lon, record.fade_margin_db))
                        })
                        .collect();
                    Some(HighlightedTargetLinks {
                        origin,
                        links,
                        thresholds: saved.thresholds_db,
                    })
                } else {
                    None
                };
            let packet_origin_coords = self.packet_delivery.display_origin_coords(mesh);
            let packet_target_coords = self.packet_delivery.display_target_coords(mesh);
            let packet_circle_coords = self.packet_delivery.display_circle();
            let packet_delivery_active = self.packet_delivery.analytical_active();
            let traffic = self.packet_delivery.traffic_highlight(mesh);
            let traffic_live = self.packet_delivery.traffic_live(mesh);
            let traffic_endpoints = self.packet_delivery.traffic_endpoints(mesh);
            let mut traffic_labels: Vec<_> = traffic_endpoints.iter().map(|&(id, _)| id).collect();
            if let Some(live) = &traffic_live {
                traffic_labels.extend(live.radios());
            }
            if let Some((highlight, ids)) = &traffic {
                let aliases = std::iter::once(highlight.actor)
                    .chain(highlight.sources.iter().map(|&(id, _)| id))
                    .chain(highlight.delivery_path.iter().copied());
                traffic_labels.extend(aliases.filter_map(|alias| ids.get(alias.checked_sub(1)? as usize).copied()));
            }
            let packet_network_result = packet_delivery_last_result.as_deref().filter(|result| {
                result.config.scope == PacketDeliveryScope::NetworkWide
            });
            let packet_circle_default_radius = self.packet_delivery.circle_radius_m;
            let coverage_mesh_cache = if packet_overlay_active {
                &mut self.packet_delivery.overlay_mesh
            } else {
                &mut self.coverage_display.mesh_cache
            };
            let coverage_use_patterns = self.coverage_settings.use_patterns;
            if !show_srtm
                && let Some(srtm) = map_manager.srtm_tiles.as_mut()
            {
                srtm.set_visible_tiles(std::collections::HashSet::new());
            }
            if !show_land_cover
                && let Some(land_cover) = map_manager.land_cover_tiles.as_mut()
            {
                land_cover.set_visible_tiles(std::collections::HashSet::new());
            }
            if !show_dsm
                && let Some(dsm) = map_manager.dsm_tiles.as_mut()
            {
                dsm.set_visible_tiles(std::collections::HashSet::new());
            }
            let srtm_tiles = &mut map_manager.srtm_tiles;
            let land_cover_tiles = &mut map_manager.land_cover_tiles;
            let dsm_tiles = &mut map_manager.dsm_tiles;
            let site_finder_hover_index = &mut self.site_scan.hover_index;
            let site_finder_results_revision = self.site_scan.results_revision;
            let site_finder_results = &self.site_scan.results;
            let site_finder_overlays = &self.site_scan.overlay_results;
            let site_finder_vector_cache = &mut self.site_display.vector_cache;
            let site_finder_vector_work = &mut self.site_display.vector_work;
            let site_finder_raster_work = &mut self.site_display.raster_work;
            let site_finder_render_revision = self.site_display.render_revision;
            let site_finder_scan_version = self.site_scan.version;
            let site_finder_resolution_preview = self.site_scan.show_site_finder_window
                && self.site_settings.show_resolution_preview;
            let site_finder_resolution_m = self.site_scan.resolution_m;
            let no_base_map = map_manager.base_map == crate::map::tiles::BaseMap::None;
            let (base_drawn, base_prev_zoom) = match map_manager.base_map {
                crate::map::tiles::BaseMap::None => (None, None),
                crate::map::tiles::BaseMap::Road => (
                    Some(map_manager.road_tiles.drawn_handle()),
                    map_manager.road_tiles.previous_zoom(),
                ),
                crate::map::tiles::BaseMap::Topographic => (
                    Some(map_manager.topographic_tiles.drawn_handle()),
                    map_manager.topographic_tiles.previous_zoom(),
                ),
                crate::map::tiles::BaseMap::Satellite => (
                    Some(map_manager.satellite_tiles.drawn_handle()),
                    map_manager.satellite_tiles.previous_zoom(),
                ),
            };
            let base_tiles = match map_manager.base_map {
                crate::map::tiles::BaseMap::None => None,
                crate::map::tiles::BaseMap::Road => {
                    Some(&mut map_manager.road_tiles as &mut dyn walkers::Tiles)
                }
                crate::map::tiles::BaseMap::Topographic => {
                    Some(&mut map_manager.topographic_tiles as &mut dyn walkers::Tiles)
                }
                crate::map::tiles::BaseMap::Satellite => {
                    Some(&mut map_manager.satellite_tiles as &mut dyn walkers::Tiles)
                }
            };

            let map_home = crate::app::default_map_center();
            // Assign a press to the ruler before Walkers responds to the drag.
            if !tile_manager_active
                && ruler_anchor_press.is_none()
                && !route_picker_active
                && packet_delivery_interaction == crate::app::packet_delivery::PacketMapInteraction::None
            {
                *ruler_anchor_press = ruler::capture_anchor(ui, viewport, &map_manager.memory, map_home, ruler_points);
            }

            // Initialize the selected background layer using the `walkers` crate.
            let map = Map::new(
                base_tiles,
                &mut map_manager.memory,
                map_home,
            )
            .zoom_with_ctrl(false)
            .zoom_speed(ui.input(map_zoom_speed))
            .drag_pan_buttons(if ruler_anchor_press.is_some()
                || dragging_node.is_some()
                || lasso_points.is_some()
                || ui.input(|i| i.modifiers.shift || i.modifiers.ctrl)
                || matches!(
                    packet_delivery_interaction,
                    crate::app::packet_delivery::PacketMapInteraction::DrawTargetCircle { .. }
                )
            {
                egui::DragPanButtons::empty()
            } else {
                egui::DragPanButtons::PRIMARY
            });

            let mut new_visible_bounds = None;
            let mut trigger_subdivide_scan = None;
            let mut keyboard_pan = None;
            let mut keyboard_zoom = 0;

            // The map rendering closure. `projector` is used to convert between geographic lat/lon and screen pixels.
            let _response = map.show(ui, |ui, response, projector, memory| {
                // The context menu is drawn after the hover cards. Check both the opening
                // click and the remembered menu state before painting above it.
                response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Other, ui.is_enabled(), "Network map. Arrow keys pan. Plus and minus zoom. Enter opens actions at the center."));
                if response.clicked_by(egui::PointerButton::Primary)
                    && response.interact_pointer_pos().is_some()
                {
                    response.request_focus();
                }
                let map_focused = response.has_focus();
                if map_focused {
                    ui.memory_mut(|memory| {
                        memory.set_focus_lock_filter(response.id, egui::EventFilter {
                            horizontal_arrows: true,
                            vertical_arrows: true,
                            ..Default::default()
                        });
                    });
                }
                let packet_picker_active = packet_delivery_interaction != crate::app::packet_delivery::PacketMapInteraction::None;
                let any_picker_active = packet_picker_active || site_target_picker_active || route_picker_active;
                let popup_open = map_popup_open(ui.ctx());
                let keyboard_navigation = map_focused && !popup_open;
                let keyboard_menu = keyboard_navigation && !tile_manager_active && !any_picker_active
                    && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                let context_menu_requested = !tile_manager_active && (response.secondary_clicked() || keyboard_menu);
                let show_map_tooltips = !tile_manager_active && !context_menu_requested && !popup_open;
                let mut hovered_result = None;
                let mut site_hover = crate::app::site_hover::Hover::Ready(None);
                if no_base_map {
                    ui.painter()
                        .rect_filled(response.rect, 0.0, egui::Color32::WHITE);
                } else if let (Some(drawn_cache), Some(prev_zoom)) =
                    (base_drawn.as_ref(), base_prev_zoom)
                {
                    let zoom = memory.zoom().round() as u8;
                    if zoom < prev_zoom {
                        let nw = projector.unproject(response.rect.min.to_vec2());
                        let se = projector.unproject(response.rect.max.to_vec2());
                        let nw_tile = crate::map::tiles::lat_lon_to_tile(nw.x(), nw.y(), zoom);
                        let se_tile = crate::map::tiles::lat_lon_to_tile(se.x(), se.y(), zoom);
                        let min_x = nw_tile.0.min(se_tile.0);
                        let max_x = nw_tile.0.max(se_tile.0);
                        let min_y = nw_tile.1.min(se_tile.1);
                        let max_y = nw_tile.1.max(se_tile.1);
                        if max_x.saturating_sub(min_x) <= 20 && max_y.saturating_sub(min_y) <= 20 {
                            for x in min_x..=max_x {
                                for y in min_y..=max_y {
                                    let tid = walkers::TileId { x, y, zoom };
                                    let has_exact = drawn_cache
                                        .try_lock()
                                        .map(|c| c.contains(&tid))
                                        .unwrap_or(false);
                                    if !has_exact {
                                        let (lon_nw, lat_nw) =
                                            crate::map::tiles::tile_to_lat_lon(x, y, zoom);
                                        let (lon_se, lat_se) =
                                            crate::map::tiles::tile_to_lat_lon(x + 1, y + 1, zoom);
                                        let p_nw = projector.project(Position::new(lon_nw, lat_nw));
                                        let p_se = projector.project(Position::new(lon_se, lat_se));
                                        let rect = egui::Rect::from_min_max(
                                            p_nw.to_pos2(),
                                            p_se.to_pos2(),
                                        );
                                        crate::map::tiles::render_retained_fallback(
                                            ui,
                                            tid,
                                            prev_zoom,
                                            rect,
                                            crate::map::tiles::FallbackPaint::opaque(
                                                crate::map::tiles::OverlayBlendMode::Normal,
                                            ),
                                            |id| drawn_cache.try_lock().ok()?.peek(id).cloned(),
                                            |_, _, _, _| None,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                if show_srtm || show_land_cover || show_dsm {
                    let nw = projector.unproject(response.rect.min.to_vec2());
                    let se = projector.unproject(response.rect.max.to_vec2());
                    let view = crate::map::raster_overlay::RasterView::new(nw, se, memory.zoom().round() as u8);
                    if show_srtm && let Some(srtm) = srtm_tiles.as_mut() {
                        let mut opts = srtm_options.clone();
                        opts.opacity = terrain_opacity;

                        // Auto-scaling logic for relative coloration modes (Rainbow/X-Ray/Colored Slope Relative)
                        if opts.draw_mode == crate::map::srtm::SrtmDrawMode::Rainbow
                            || opts.draw_mode == crate::map::srtm::SrtmDrawMode::XRay
                            || opts.draw_mode == crate::map::srtm::SrtmDrawMode::XRayInverted
                            || opts.draw_mode == crate::map::srtm::SrtmDrawMode::ColoredSlopeRelative
                        {
                            let limits = terrain_queries.scale.request(
                                terrain_manager,
                                ui.ctx(),
                                [se.y().min(nw.y()), se.y().max(nw.y()), nw.x().min(se.x()), nw.x().max(se.x())],
                                map_terrain::scale,
                            ).or_else(|| terrain_queries.scale.previous()).flatten();
                            if let Some((low, high)) = limits {
                                opts.bottom_elevation_m = low;
                                opts.top_elevation_m = high;
                            }
                        }

                        srtm.set_options(opts);
                        view.paint(ui, projector, srtm, terrain_blend_mode);
                    }
                    if show_land_cover && let Some(layer) = land_cover_tiles.as_mut() {
                        layer.set_opacity(land_cover_opacity);
                        view.paint(ui, projector, layer, land_cover_blend_mode);
                    }
                    if show_dsm && let Some(layer) = dsm_tiles.as_mut() {
                        layer.set_sources(dsm_source_settings);
                        layer.set_opacity(dsm_opacity);
                        layer.set_draw_mode(dsm_draw_mode);
                        layer.set_viewport_bounds(crate::engine::itm_dsm::GeoBounds {
                            west: nw.x(), south: se.y(), east: se.x(), north: nw.y(),
                        });
                        view.paint(ui, projector, layer, dsm_blend_mode);
                    }
                }

                // --- Terrain Tile Status Overlay ---
                // Answers "do we actually have elevation data here?" at a
                // glance: green = loaded, amber = downloading, red = failed,
                // gray = confirmed no data.
                if show_terrain_status {
                    let statuses = terrain_manager.tile_statuses();
                    if !statuses.is_empty() {
                        use crate::engine::terrain::TileStatusKind;
                        let nw = projector.unproject(response.rect.min.to_vec2());
                        let se = projector.unproject(response.rect.max.to_vec2());
                        let lat_min = se.y().min(nw.y());
                        let lat_max = se.y().max(nw.y());
                        let lon_min = nw.x().min(se.x());
                        let lon_max = nw.x().max(se.x());

                        let hover_pt = response.hover_pos();
                        let mut hover_lines: Vec<String> = Vec::new();
                        let mut any_downloading = false;

                        for st in &statuses {
                            let b = st.bounds;
                            if b.east < lon_min
                                || b.west > lon_max
                                || b.north < lat_min
                                || b.south > lat_max
                            {
                                continue;
                            }
                            let p_nw = projector.project(Position::new(b.west, b.north)).to_pos2();
                            let p_se = projector.project(Position::new(b.east, b.south)).to_pos2();
                            let rect = egui::Rect::from_min_max(p_nw, p_se);
                            if rect.width() < 4.0 || rect.height() < 4.0 {
                                continue; // too zoomed out to be legible
                            }

                            let (fill, stroke_color, state_text) = match st.kind {
                                TileStatusKind::Ready => (
                                    egui::Color32::from_rgba_unmultiplied(60, 180, 90, 10),
                                    egui::Color32::from_rgba_unmultiplied(60, 180, 90, 90),
                                    "loaded".to_string(),
                                ),
                                TileStatusKind::Downloading => {
                                    any_downloading = true;
                                    (
                                        egui::Color32::from_rgba_unmultiplied(240, 170, 40, 40),
                                        egui::Color32::from_rgb(240, 170, 40),
                                        "downloading...".to_string(),
                                    )
                                }
                                TileStatusKind::Failed { retry_in_secs } => (
                                    egui::Color32::from_rgba_unmultiplied(220, 60, 50, 45),
                                    egui::Color32::from_rgb(220, 60, 50),
                                    format!("failed (auto-retry in {}s)", retry_in_secs),
                                ),
                                TileStatusKind::NoData => (
                                    egui::Color32::from_rgba_unmultiplied(128, 128, 128, 25),
                                    egui::Color32::from_rgba_unmultiplied(128, 128, 128, 120),
                                    "no data".to_string(),
                                ),
                            };

                            ui.painter().rect(
                                rect,
                                0.0,
                                fill,
                                egui::Stroke::new(1.0, stroke_color),
                                egui::StrokeKind::Inside,
                            );

                            if let Some(hp) = hover_pt
                                && rect.contains(hp) {
                                    hover_lines.push(format!("{}: {}", st.source.label(), state_text));
                                }
                        }

                        // Tooltip only when something needs attention, so
                        // normal browsing stays quiet.
                        if hover_lines.iter().any(|l| !l.ends_with("loaded")) {
                            let layer_id = egui::LayerId::new(
                                egui::Order::Tooltip,
                                egui::Id::new("terrain_status_hover"),
                            );
                            if show_map_tooltips {
                                show_tooltip_at_pointer(
                                    ui.ctx(),
                                    layer_id,
                                    egui::Id::new("terrain_status_hover_id"),
                                    |ui| {
                                        ui.label(egui::RichText::new("Terrain tiles").strong());
                                        for line in &hover_lines {
                                            ui.label(line);
                                        }
                                    },
                                );
                            }
                        }

                        if any_downloading {
                            ui.ctx()
                                .request_repaint_after(std::time::Duration::from_millis(500));
                        }
                    }
                }

                // Workers cull, simplify and tessellate authored geometry. The
                // paint callback only submits retained meshes and bounded labels.
                if show_vectors && let Some(frame) = vector_render.frame(vector_overlays, projector, response.rect, ui.ctx()) {
                    frame.paint(ui, response.rect);
                }

                self.viewshed.paint(ui, projector, response.rect);

                // --- Coverage Hexagons ---
                // Each layer (stale previous run, current run) keeps a mesh cache built once at
                // the camera `coverage_origin`; while the cells and style are unchanged it is only
                // re-transformed for pan/zoom. The fixed `0x2000_..._000N` keys identify each
                // layer's multiply-blend GPU callback (1 = Site Finder vectors, 2 = Site Finder
                // raster, 3 = coverage, 4 = previous coverage), so they must stay distinct.

                let visible_neighbors: std::collections::HashSet<crate::graph::models::NodeId> =
                    self.neighbor_filter.map_or_else(std::collections::HashSet::new, |center| {
                        mesh.links()
                            .filter(|link| link.snr_db >= self.global_snr_threshold)
                            .filter_map(|link| {
                                if link.source_id == center {
                                    Some(link.target_id)
                                } else if link.target_id == center {
                                    Some(link.source_id)
                                } else {
                                    None
                                }
                            })
                            .collect()
                    });

                let neighbor_filter = self.neighbor_filter;
                let node_visible = |node: &NodeProfile| {
                    !node.hidden && neighbor_filter.is_none_or(|center: NodeId| {
                        node.id == center || visible_neighbors.contains(&node.id)
                    })
                };
                let hover_pos = response.hover_pos();
                let mut hover_geo = None;
                if let Some(pos) = hover_pos {
                    hover_geo = Some(projector.unproject(pos.to_vec2()));
                }
                // The node card owns the pointer whenever it is over a node, so
                // tooltips for whatever lies underneath (hexels, rings, ham
                // markers) stay hidden. Drawn together at the same anchor they
                // overlap and trade places frame to frame.
                let hovered_node = hover_pos.filter(|_| !tile_manager_active).and_then(|pos| {
                    nearest_map_node(mesh.nodes().filter(|node| node_visible(node)), projector, pos, 10.0)
                        .map(|node| node.id)
                });
                let pointer_over_node = hovered_node.is_some();
                let mut coverage_lookup = crate::app::coverage_hover::Lookup::Ready(None);

                let current_zoom = memory.zoom();
                let current_center = projector.unproject(response.rect.center().to_vec2());
                let current_center_screen = projector.project(current_center).to_pos2();
                let num_hexes = coverage_cache.len();
                let prev_num_hexes = previous_coverage_cache.len();

                let coverage_style = CoverageMeshStyle {
                    opacity: self.coverage_settings.opacity,
                    patterns: coverage_use_patterns && dragging_node.is_none(),
                };
                let coverage_origin = CoverageMeshOrigin {
                    geographic: current_center,
                    screen: current_center_screen,
                    zoom: current_zoom,
                };

                // Multiply blend draws the meshes through a GPU callback; text/pattern shapes cannot
                // go through it and are painted normally on top.
                let draw_coverage_shapes = |ui: &mut egui::Ui, frame: CoverageMeshFrame, cache: &mut CoverageMeshCacheEntry, blend_mode: crate::map::tiles::OverlayBlendMode, opacity: f32, key: u64| {
                    if frame.shapes.is_empty() || opacity <= 0.0 { return; }

                    if blend_mode == crate::map::tiles::OverlayBlendMode::Multiply {
                        if let Some(callback) = cache.multiply_callback(&frame, key, ui.clip_rect()) {
                            ui.painter().add(egui::Shape::Callback(callback));
                        }

                        let mut text_shapes = Vec::new();
                        for shape in frame.shapes {
                            if !matches!(shape, egui::Shape::Mesh(_)) {
                                text_shapes.push(shape);
                            }
                        }
                        if !text_shapes.is_empty() {
                            ui.painter().extend(text_shapes);
                        }
                    } else {
                        ui.painter().extend(frame.shapes);
                    }
                };

                // Meshes are built on a worker (see `CoverageMeshSlot`); until a build lands,
                // each layer keeps drawing the last mesh it had.
                if build_preview.is_none() && prev_num_hexes > 0 {
                    previous_coverage_mesh_cache
                        .collect(|glyphs| pattern_glyph_shapes(ui.painter(), glyphs));
                    if let Some(cache) = previous_coverage_mesh_cache.entry.as_mut() {
                        let frame = cache.frame(CoverageMeshView {
                            projected_origin: projector.project(cache.geographic_origin()).to_pos2(),
                            zoom: current_zoom,
                            clip_rect: ui.clip_rect(),
                        });
                        draw_coverage_shapes(ui, frame, cache, self.coverage_settings.blend_mode, self.coverage_settings.opacity, 0x2000_0000_0000_0004);
                    }
                    // Dimmed: this layer is a stale coverage retained while its replacement is
                    // still computing. It never shows patterns.
                    previous_coverage_mesh_cache.ensure_build(
                        ui.ctx(),
                        &self.coverage_display.previous_coverage_cache,
                        CoverageMeshStyle {
                            patterns: false,
                            ..coverage_style
                        },
                        coverage_origin,
                        crate::app::STALE_COVERAGE_DIM,
                    );
                }

                if let Some(preview) = &build_preview {
                    preview.paint(ui, response.rect, projector);
                } else if num_hexes > 0 {
                    coverage_mesh_cache.collect(|glyphs| pattern_glyph_shapes(ui.painter(), glyphs));
                    if let Some(cache) = coverage_mesh_cache.entry.as_mut() {
                        let frame = cache.frame(CoverageMeshView {
                            projected_origin: projector.project(cache.geographic_origin()).to_pos2(),
                            zoom: current_zoom,
                            clip_rect: ui.clip_rect(),
                        });
                        draw_coverage_shapes(ui, frame, cache, self.coverage_settings.blend_mode, self.coverage_settings.opacity, 0x2000_0000_0000_0003);
                    }
                    coverage_mesh_cache.ensure_build(
                        ui.ctx(),
                        coverage_cells,
                        coverage_style,
                        coverage_origin,
                        1.0,
                    );
                }

                // Site Finder Heatmap: base grid first, then recursion
                // overlays, so the finest cells paint on top.
                if (!site_finder_results.is_empty() || !site_finder_overlays.is_empty())
                    && show_site_finder
                {
                    let zoom = memory.zoom() as f32;
                    let vector_rendered = paint_site_finder_vector_overlay(
                        ui.painter(),
                        SiteFinderVectorRenderInput {
                            clip_rect: response.rect,
                            projector,
                            zoom: zoom as f64,
                            results: site_finder_results,
                            overlays: site_finder_overlays,
                            opacity: self.site_display.opacity,
                            blend_mode: self.site_display.blend_mode,
                            revision: site_finder_render_revision,
                            scan_version: site_finder_scan_version,
                        },
                        site_finder_vector_cache,
                        site_finder_vector_work,
                    );

                    // Rebuild at integer zoom boundaries so rasterized grid
                    // lines are evaluated at approximately their displayed
                    // size instead of scaling a stale outlined texture across
                    // several zoom levels.
                    let raster_zoom = zoom.round();
                    // Prepare the preview while a large vector view is still
                    // visible, so the first wheel frame can use it immediately.
                    if site_finder_results.len() + site_finder_overlays.len()
                        > SITE_FINDER_RASTER_PREVIEW_MIN_HEXES
                        && let Some(ready) = poll_site_finder_raster(
                            ui.ctx(),
                            SiteFinderRasterInput {
                                results: site_finder_results,
                                overlays: site_finder_overlays,
                                zoom: raster_zoom,
                                opacity: self.site_display.opacity,
                                revision: site_finder_render_revision,
                                scan_version: site_finder_scan_version,
                                blend_mode: self.site_display.blend_mode,
                            },
                            site_finder_raster_work,
                        )
                    {
                        self.site_display.raster_bounds = Some(ready.bounds);
                        self.site_display.raster_size = ready.size;
                        self.site_display.raster_multiply_pixels = Some(ready.multiply_pixels);
                        self.site_display.raster = Some(ui.ctx().load_texture(
                            "site_finder_raster", ready.image, egui::TextureOptions::LINEAR,
                        ));
                    }

                    // The raster stands in only while vectors are not drawn, and only if the ready
                    // image still matches the current scan, opacity and blend and the live results
                    // have merely grown since it was built.
                    if !vector_rendered
                        && let Some(texture) = &self.site_display.raster
                        && site_finder_raster_work.can_display(
                            site_finder_scan_version, self.site_display.opacity, self.site_display.blend_mode,
                            site_finder_results, site_finder_overlays,
                        )
                        && let Some((min_lat, min_lon, max_lat, max_lon)) = self.site_display.raster_bounds {
                            let p_tl = projector.project(Position::new(min_lon, max_lat));
                            let p_br = projector.project(Position::new(max_lon, min_lat));
                            let rect = egui::Rect::from_min_max(
                                egui::pos2(p_tl.x, p_tl.y),
                                egui::pos2(p_br.x, p_br.y),
                            );

                            if self.site_display.opacity > 0.0 {
                                if self.site_display.blend_mode
                                    == crate::map::tiles::OverlayBlendMode::Multiply
                                {
                                    if let Some(pixels) =
                                        &self.site_display.raster_multiply_pixels
                                    {
                                        let callback_revision = site_finder_raster_work.callback_revision();
                                        ui.painter().add(
                                            crate::map::blend::image_callback(
                                                0x2000_0000_0000_0002,
                                                callback_revision,
                                                pixels.clone(),
                                                self.site_display.raster_size,
                                                rect,
                                            ),
                                        );
                                    }
                                } else {
                                    let mut mesh = egui::Mesh::with_texture(texture.id());
                                    let alpha = (self.site_display.opacity * 255.0) as u8;
                                    let tint = egui::Color32::from_rgba_premultiplied(
                                        alpha, alpha, alpha, alpha,
                                    );

                                    mesh.add_rect_with_uv(
                                        rect,
                                        egui::Rect::from_min_max(
                                            egui::pos2(0.0, 0.0),
                                            egui::pos2(1.0, 1.0),
                                        ),
                                        tint,
                                    );

                                    ui.painter().add(egui::Shape::mesh(mesh));
                                }
                            }
                        }
                    if let Some(pointer) = response.hover_pos() {
                        let hover_pos = projector.unproject(pointer.to_vec2());
                        site_hover = site_finder_hover_index.frame(
                            site_finder_results_revision, site_finder_results, site_finder_overlays,
                            (hover_pos.y(), hover_pos.x()), || crate::app::repaint_wake(ui.ctx()),
                        );
                        hovered_result = site_hover.row();
                    }

                    if let Some(res) = hovered_result {
                        let layer_id = egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("sf_hover"));
                        if !pointer_over_node && show_map_tooltips {
                            show_tooltip_at_pointer(ui.ctx(), layer_id, egui::Id::new("sf_hover_id"), |ui| {
                            super::site_score::show(ui, &res, self.site_scan.completed_assumptions.as_deref().or(self.site_scan.scan_assumptions.as_deref()));
                            ui.separator();
                            match terrain_queries.site.request(
                                terrain_manager, ui.ctx(), (res.lat, res.lon, res.resolution_m), map_terrain::site,
                            ) {
                                Some(Some(elevation)) => {
                                    let fortuity = res.score as f64 / elevation.max(1.0).powi(2);
                                    ui.label(format!("Sampled ground elevation: {}", self.unit_system.height(elevation)));
                                    ui.label(format!("Fortuity Score: {fortuity:.6}"));
                                }
                                Some(None) => { ui.weak("Cached ground elevation unavailable."); }
                                None => { ui.weak("Checking cached ground elevation…"); }
                            }
                        });
                        }
                    }

                    if let Some(h_res) = self.site_scan.highlighted_site.as_ref() {
                        let center = projector.project(Position::new(h_res.lon, h_res.lat));
                        let c = egui::pos2(center.x, center.y);
                        let lat_rad = h_res.lat.to_radians();
                        let zoom = memory.zoom();
                        // Web Mercator ground resolution at this latitude and zoom (256 px tiles).
                        let meters_per_pixel = 156543.03392 * lat_rad.cos() / (2.0_f64.powf(zoom));
                        let r_px = (h_res.resolution_m / meters_per_pixel) as f32;
                        let rx_px = r_px
                            * crate::engine::site_finder::hex_ground_x_scale(h_res.lat) as f32;

                        let mut hex_points = Vec::new();
                        for i in 0..6 {
                            let angle_deg = 30.0 + i as f32 * 60.0;
                            let angle_rad = angle_deg.to_radians();
                            hex_points.push(egui::pos2(
                                c.x + rx_px * angle_rad.cos(),
                                c.y - r_px * angle_rad.sin() // -y because egui y is down
                            ));
                        }

                        ui.painter().add(egui::Shape::closed_line(
                            hex_points,
                            egui::Stroke::new(3.0, egui::Color32::BLACK)
                        ));
                    }

                    if let Some(bounds) = self.downloads.selected_download_bounds {
                        let p1 = projector.project(Position::new(bounds.west, bounds.north)).to_pos2();
                        let p2 = projector.project(Position::new(bounds.east, bounds.north)).to_pos2();
                        let p3 = projector.project(Position::new(bounds.east, bounds.south)).to_pos2();
                        let p4 = projector.project(Position::new(bounds.west, bounds.south)).to_pos2();

                        ui.painter().add(egui::Shape::convex_polygon(
                            vec![p1, p2, p3, p4],
                            egui::Color32::from_rgba_unmultiplied(235, 64, 52, 25),
                            egui::Stroke::NONE
                        ));

                        ui.painter().add(egui::Shape::closed_line(
                            vec![p1, p2, p3, p4],
                            egui::Stroke::new(3.0, egui::Color32::from_rgb(235, 64, 52))
                        ));
                    }
                }

                if let Some(county) = self.amateur.highlighted_county.as_ref() {
                    use super::county_outline::{COUNTY_COLOR, CountyGeometry};

                    let mut min_x = f32::INFINITY;
                    let mut max_x = f32::NEG_INFINITY;
                    let mut rings = Vec::new();
                    for ring in &county.rings {
                        if ring.len() < 3 {
                            continue;
                        }
                        let pts: Vec<egui::Pos2> = ring
                            .iter()
                            .map(|&(lat, lon)| {
                                let p = projector
                                    .project(Position::new(lon, lat))
                                    .to_pos2();
                                min_x = min_x.min(p.x);
                                max_x = max_x.max(p.x);
                                p
                            })
                            .collect();
                        rings.push(pts);
                    }
                    let painter = ui.painter().with_clip_rect(response.rect);
                    let geometry = Arc::new(CountyGeometry { rings, segments: None });
                    self.county_glow.paint(&painter, geometry.clone());
                    for ring in &geometry.rings {
                        painter.add(egui::Shape::closed_line(
                            ring.clone(),
                            egui::Stroke::new(2.5, COUNTY_COLOR),
                        ));
                    }
                    if max_x - min_x >= 72.0 {
                        let label_pos = projector
                            .project(Position::new(county.lon, county.lat))
                            .to_pos2();
                        let label = if county.state_code.is_empty() {
                            county.name.clone()
                        } else {
                            format!("{}, {}", county.name, county.state_code)
                        };
                        let galley = ui.painter().layout_no_wrap(
                            label,
                            egui::FontId::proportional(13.0),
                            egui::Color32::from_rgb(255, 238, 251),
                        );
                        let pill = egui::Rect::from_center_size(
                            label_pos,
                            galley.size() + egui::vec2(14.0, 6.0),
                        );
                        ui.painter().rect_filled(
                            pill,
                            5.0,
                            egui::Color32::from_rgba_unmultiplied(15, 23, 42, 210),
                        );
                        ui.painter().rect_stroke(
                            pill,
                            5.0,
                            egui::Stroke::new(1.0, COUNTY_COLOR),
                            egui::StrokeKind::Inside,
                        );
                        ui.painter().galley(
                            pill.min + egui::vec2(7.0, 3.0),
                            galley,
                            egui::Color32::from_rgb(255, 238, 251),
                        );
                    }
                } else {
                    self.county_glow.clear();
                }

                if build_preview.is_none() && let Some(geo) = hover_geo {
                    coverage_lookup = coverage_hover.frame(
                        coverage_source, coverage_cells, (geo.x(),geo.y()),
                        || crate::app::repaint_wake(ui.ctx()),
                    );
                }
                let hovered_coverage = coverage_lookup.ordinal().and_then(|i|coverage_cache.get(i));

                if let Some(hovered_coverage) = hovered_coverage
                    && !pointer_over_node
                    && show_map_tooltips
                {
                    let layer_id = egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("coverage_hover"));
                    show_tooltip_at_pointer(ui.ctx(), layer_id, egui::Id::new("coverage_hover_id"), |ui| {
                            ui.style_mut().override_text_style = Some(egui::TextStyle::Monospace);
                            if !self.height_study.show_impact && !packet_overlay_active {
                                show_rf_coverage_cell(ui, hovered_coverage, missing_terrain_help);
                            } else if hovered_coverage.unavailable_offline {
                                if packet_overlay_active {
                                    ui.strong("Packet Delivery: RF estimate unavailable");
                                    ui.label("This cell was excluded from the probability averages.");
                                } else {
                                    ui.strong("Coverage unavailable: missing terrain");
                                    ui.label(missing_terrain_help);
                                }
                            } else if self.height_study.show_impact {
                                let gained = hovered_coverage.color_rgba == crate::app::height_study::HEIGHT_GAIN_COLOR;
                                ui.strong(if gained { "Gained at higher height" } else { "Lost at higher height" });
                                ui.label(format!(
                                    "{} fade margin: {:.1} dB",
                                    if gained { "Higher-height" } else { "Baseline" },
                                    hovered_coverage.snr_db
                                ));
                            } else if packet_overlay_active {
                                let pct = hovered_coverage.snr_db;
                                if pct <= 0.0 {
                                    ui.strong("Packet Delivery: 0.0% (Unreached)");
                                    ui.label("No final hop to this hexel passed the delivery settings.");
                                } else {
                                    ui.strong(format!("Packet Delivery Chance: {:.1}%", pct));
                                    if let (Some(details), Some(result)) = (
                                        &hovered_coverage.best_unit,
                                        &packet_delivery_last_result,
                                    ) {
                                        let contributors =
                                            crate::analysis::packet_delivery::hexel_repeater_contributions(
                                                details,
                                                &result.reachability.repeater_probs,
                                                result.config.prob_model,
                                                result.config.minimum_margin_db,
                                                result.config.minimum_success_prob,
                                            );
                                        if !contributors.is_empty() {
                                            ui.separator();
                                            for row in contributors.iter().take(4) {
                                                ui.label(format!(
                                                    "{}: Node {:.0}% × Link {:.0}% ({:+.1} dB) → {:.1}%",
                                                    row.display_name,
                                                    row.repeater_rx_prob * 100.0,
                                                    row.link_prob * 100.0,
                                                    row.margin_db,
                                                    row.combined_contribution * 100.0
                                                ));
                                            }
                                            if contributors.len() > 4 {
                                                ui.label(format!(
                                                    "… and {} more repeaters",
                                                    contributors.len() - 4
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                    });
                }

                // --- FCC amateur license overlay ---
                //
                // These are clustered, geocoded mailing addresses rather than
                // graph nodes. They never participate in the mesh's all-pairs
                // recalculation unless the user explicitly creates nodes or
                // starts candidate-link analysis.
                if show_amateur_overlay {
                    for link in amateur_candidate_links.iter() {
                        let a = projector
                            .project(Position::new(link.source_lon, link.source_lat))
                            .to_pos2();
                        let b = projector
                            .project(Position::new(link.target_lon, link.target_lat))
                            .to_pos2();
                        let worst = link.snr_forward.min(link.snr_reverse);
                        let color = if worst >= crate::app::ui::GOOD_MARGIN_DB {
                            egui::Color32::from_rgb(80, 220, 120)
                        } else if worst >= crate::app::ui::FAIR_MARGIN_DB {
                            egui::Color32::from_rgb(230, 210, 70)
                        } else {
                            egui::Color32::from_rgb(235, 135, 70)
                        };
                        ui.painter().line_segment(
                            [a, b],
                            egui::Stroke::new(
                                3.0,
                                egui::Color32::from_rgba_unmultiplied(0, 0, 0, 90),
                            ),
                        );
                        ui.painter()
                            .line_segment([a, b], egui::Stroke::new(2.0, color));
                    }
                }

                let mut hovered_amateur_marker: Option<&crate::amateur::HamMarker> = None;
                let mut hovered_amateur_distance = f32::MAX;
                if show_amateur_overlay {
                    let pointer = response.hover_pos();
                    let mut occupied_label_rects = Vec::<egui::Rect>::new();
                    for marker in amateur_markers.iter() {
                        let center = projector
                            .project(Position::new(marker.lon, marker.lat))
                            .to_pos2();
                        if !response.rect.expand(24.0).contains(center) {
                            continue;
                        }
                        if let Some(point) = &self.amateur.highlighted_find_point
                            && let Some(id) = point.license_id
                            && response.rect.contains(center)
                            && marker.single.as_ref().map_or_else(
                                || (marker.south..=marker.north).contains(&point.lat)
                                    && (marker.west..=marker.east).contains(&point.lon),
                                |license| license.uls_id == id,
                            )
                        {
                            clear_highlighted_find_point = true;
                        }
                        let radius = if marker.license_count == 1 {
                            6.0
                        } else {
                            (8.0 + (marker.license_count as f32).ln() * 2.2).min(21.0)
                        };
                        let is_selected = marker
                            .single
                            .as_ref()
                            .is_some_and(|license| amateur_selected.contains(&license.uls_id))
                            || amateur_selected_locations.iter().any(|(lat, lon)| {
                                *lon >= marker.west
                                    && *lon <= marker.east
                                    && *lat >= marker.south
                                    && *lat <= marker.north
                            });
                        let fill = ham_marker_color(amateur_color_mode, marker,
                            amateur_view.as_ref().map(|(_, view)| view.as_ref()), amateur_cached_site_scores);
                        ui.painter().circle_filled(center, radius, fill);
                        ui.painter().circle_stroke(
                            center,
                            radius + 1.0,
                            egui::Stroke::new(
                                if is_selected { 3.0 } else { 1.5 },
                                if is_selected {
                                    egui::Color32::from_rgb(255, 145, 35)
                                } else {
                                    egui::Color32::from_rgb(245, 245, 245)
                                },
                            ),
                        );
                        let marker_text = if marker.license_count > 1 {
                            marker.license_count.to_string()
                        } else {
                            ham_operator_class_symbol(&marker.representative_operator_class)
                        };
                        let marker_font = egui::FontId::proportional(
                            if marker.license_count > 1 { 10.0 } else { 9.0 },
                        );
                        ui.painter().text(
                            center + egui::vec2(0.5, 1.0),
                            egui::Align2::CENTER_CENTER,
                            &marker_text,
                            marker_font.clone(),
                            egui::Color32::from_black_alpha(190),
                        );
                        ui.painter().text(
                            center,
                            egui::Align2::CENTER_CENTER,
                            marker_text,
                            marker_font,
                            egui::Color32::WHITE,
                        );
                        if show_amateur_callsigns {
                            let label = if marker.license_count == 1 {
                                marker.representative_callsign.clone()
                            } else {
                                format!(
                                    "{} +{}",
                                    marker.representative_callsign,
                                    marker.license_count - 1
                                )
                            };
                            let label_position = center + egui::vec2(radius + 4.0, 0.0);
                            let label_rect = egui::Rect::from_min_size(
                                label_position - egui::vec2(0.0, 7.0),
                                egui::vec2(label.chars().count() as f32 * 6.6 + 3.0, 14.0),
                            );
                            let overlaps = occupied_label_rects
                                .iter()
                                .any(|occupied| occupied.expand(2.0).intersects(label_rect));
                            if is_selected || !overlaps {
                                occupied_label_rects.push(label_rect);
                                ui.painter().text(
                                    label_position + egui::vec2(1.0, 1.0),
                                    egui::Align2::LEFT_CENTER,
                                    &label,
                                    egui::FontId::proportional(11.0),
                                    egui::Color32::BLACK,
                                );
                                ui.painter().text(
                                    label_position,
                                    egui::Align2::LEFT_CENTER,
                                    label,
                                    egui::FontId::proportional(11.0),
                                    egui::Color32::WHITE,
                                );
                            }
                        }
                        if let Some(pointer) = pointer {
                            let distance = pointer.distance(center);
                            if distance <= radius + 4.0 && distance < hovered_amateur_distance {
                                hovered_amateur_distance = distance;
                                hovered_amateur_marker = Some(marker);
                            }
                        }
                    }
                }

                if !clear_highlighted_find_point
                    && let Some(point) = &self.amateur.highlighted_find_point
                {
                    let pos = projector.project(Position::new(point.lon, point.lat)).to_pos2();
                    if response.rect.contains(pos) {
                        point.paint(ui.painter(), pos);
                    }
                }

                if let Some(marker) = hovered_amateur_marker.as_ref() {
                    let layer_id = egui::LayerId::new(
                        egui::Order::Tooltip,
                        egui::Id::new("amateur_marker_hover"),
                    );
                    if !pointer_over_node && show_map_tooltips {
                        show_tooltip_at_pointer(
                            ui.ctx(),
                            layer_id,
                            egui::Id::new("amateur_marker_hover_id"),
                            |ui| {
                            if let Some(license) = &marker.single {
                                ui.strong(&license.callsign);
                                ui.label(format!(
                                    "{} · {}",
                                    license.status_label(),
                                    license.class_label()
                                ));
                                ui.label(&license.entity_name);
                                ui.small(license.display_address());
                                ui.colored_label(
                                    egui::Color32::from_rgb(225, 170, 70),
                                    crate::app::amateur_ui::license_location_summary(&license.location_quality),
                                );
                                ui.small("Click to select; Ctrl-click toggles selection.");
                            } else {
                                ui.strong(format!(
                                    "{} FCC licenses",
                                    marker.license_count
                                ));
                                if marker.address_count == 1 {
                                    ui.label("Multiple licenses share this address.");
                                } else {
                                    ui.label(format!(
                                        "{} addresses are clustered here.",
                                        marker.address_count
                                    ));
                                }
                                ui.small("Click to zoom or browse the grouped licenses.");
                            }
                            if amateur_color_mode
                                == crate::app::amateur_ui::HamColorMode::SiteFinderScore
                            {
                                if marker.location_count > 1 {
                                    ui.small(
                                        "Zoom in to score the individual locations in this cluster.",
                                    );
                                } else if amateur_view.is_none() {
                                    ui.small("Site Finder score inputs are being prepared.");
                                } else if let Some(score) = amateur_loaded_site_scores
                                    .get(&(marker.lat.to_bits(), marker.lon.to_bits()))
                                    .copied()
                                    .or_else(|| {
                                        amateur_cached_site_scores
                                            .get(&(marker.lat.to_bits(), marker.lon.to_bits()))
                                            .map(|breakdown| breakdown.score)
                                    })
                                {
                                    ui.label(format!("Site Finder score: {score:.1}"));
                                } else if amateur_failed_site_scores
                                    .contains(&(marker.lat.to_bits(), marker.lon.to_bits()))
                                {
                                    ui.small(
                                        "Site Finder score is unavailable; pan away and back to retry.",
                                    );
                                } else {
                                    ui.horizontal(|ui| {
                                        ui.spinner();
                                        ui.small("Site Finder score is being calculated.");
                                    });
                                }
                            }
                        });
                    }
                }

                if show_route_plan {
                    route_plan.paint(ui, projector, response.rect);
                }
                if let Some(preview) = &route_preview {
                    preview.paint(ui, projector);
                }
                // The search result is only a preview until the user applies it.
                if let Some(preview)=&portfolio_preview{
                    preview.paint(ui.painter(),|(lat,lon)|Some(projector.project(Position::new(lon,lat)).to_pos2()));
                }
                if let Some(points) = &repeater_path_preview {
                    let projected: Vec<_> = points.iter().map(|&(lat, lon)| {
                        projector.project(Position::new(lon, lat)).to_pos2()
                    }).collect();
                    for pair in projected.windows(2) {
                        ui.painter().line_segment([pair[0], pair[1]], egui::Stroke::new(3.0, egui::Color32::from_rgb(0, 190, 230)));
                    }
                    for point in projected.iter().skip(1).take(projected.len().saturating_sub(2)) {
                        ui.painter().circle_filled(*point, 7.0, egui::Color32::from_rgb(0, 190, 230));
                        ui.painter().circle_stroke(*point, 7.0, egui::Stroke::new(1.5, egui::Color32::WHITE));
                    }
                }

                let mut packet_link_range = None;
                // --- Network Links ---
                if *view_mode == ViewMode::Global {
                    let mut closest_link_dist = f32::MAX;
                    let mut new_hovered_link = None;

                    let mut node_projections = std::collections::HashMap::new();
                    for node in mesh.nodes() {
                        if node.hidden { continue; }
                        let proj = projector.project(Position::new(node.lon, node.lat));
                        #[cfg(test)]
                        ui.ctx().data_mut(|d|d.insert_temp(egui::Id::new(("journey-map-node",node.id)),proj.to_pos2()));
                        node_projections.insert(
                            &node.id,
                            proj
                        );
                    }

                    let preview_link_pair =
                        preview_link_pair(mesh, selected_nodes, dragging_node.is_some());
                    if preview_link_pair.is_none() {
                        self.link_inspection.preview_link_eval = None;
                    }
                    let mut hovering_preview_link = false;

                    if effective_link_view_mode == LinkViewMode::ConnectivityPotential && connectivity_scores.is_none() {
                        ui.painter().text(response.rect.left_top() + egui::vec2(12.0,36.0),egui::Align2::LEFT_TOP,"Updating connectivity potential…",egui::FontId::proportional(14.0),egui::Color32::WHITE);
                    }
                    if let Some(displayed) = self.link_display.styled_links(
                        mesh, effective_link_view_mode, self.global_snr_threshold,
                        connectivity_scores.as_ref(), dragging_node.is_some(), ui.ctx(),
                    ) {
                        // Project this frame's positions and paint selected links last, with
                        // filtering and normalization shared by the cached map style and export.
                        packet_link_range = Some(displayed.range);
                        for link in displayed.in_paint_order(selected_nodes) {
                        if self.height_study.map_links().is_some_and(|study| study.replaces(link.source_id, link.target_id)) {
                            continue;
                        }
                        if let (Some(&p1), Some(&p2)) = (
                            node_projections.get(&link.source_id),
                            node_projections.get(&link.target_id),
                        ) {
                            // Node marker radii in px (selected nodes draw larger); the arrow shaft
                            // starts just outside them.
                            let r1 = if selected_nodes.contains(&link.source_id) { 9.0 } else { 7.0 };
                            let r2 = if selected_nodes.contains(&link.target_id) { 9.0 } else { 7.0 };

                            // While this exact direction's evaluation overlay is showing, pull its
                            // whisker out to the overlay's outer edge so the overlay doesn't cover it.
                            let is_selected_direction = selected_link.as_ref().is_some_and(|(s, d)| {
                                *s == link.source_id && *d == link.target_id
                            });
                            let whisker_edge_px = is_selected_direction
                                .then_some(LINK_OVERLAY_OFFSET_PX + LINK_OVERLAY_STROKE_WIDTH / 2.0 + LINK_OVERLAY_WHISKER_MARGIN);

                            let link_geom = directional_link_geometry(
                                egui::pos2(p1.x, p1.y),
                                egui::pos2(p2.x, p2.y),
                                r1,
                                r2,
                                ui.painter().clip_rect(),
                                whisker_edge_px,
                            );

                            // Hit-test against the actual drawn shaft and whisker (not the raw
                            // node-to-node centerline) so hover/click picks the direction whose
                            // visible line is closest to the pointer.
                            if let (Some(hover), Some(geom)) = (hover_pos, &link_geom)
                                && !pointer_over_node {
                                    let mut distance = distance_point_to_segment(hover, geom.start, geom.end)
                                        .min(distance_point_to_segment(hover, geom.whisker_start, geom.whisker_end));
                                    if let Some(barb_end) = geom.whisker_barb_end {
                                        distance = distance.min(distance_point_to_segment(hover, geom.whisker_end, barb_end));
                                    }

                                    if distance < 6.0 && distance <= closest_link_dist {
                                        closest_link_dist = distance;
                                        new_hovered_link = Some((link.source_id, link.target_id));
                                    }
                                }

                            let is_highlighted = selected_nodes.contains(&link.source_id)
                                || selected_nodes.contains(&link.target_id);

                            if let Some(geom) = &link_geom {
                                let highlight = if is_selected_direction {
                                    DirectionHighlight::EvaluationOverlay
                                } else {
                                    DirectionHighlight::None
                                };
                                for stroke in link_strokes(selected_nodes, (link.source_id, link.target_id), link.color, highlight) {
                                    paint_directional_link_geometry(ui.painter(), geom, stroke);
                                }
                            }
                            if is_highlighted {
                                let rect = response.rect;
                                let p1_pos = egui::pos2(p1.x, p1.y);
                                let p2_pos = egui::pos2(p2.x, p2.y);
                                let p1_in = rect.contains(p1_pos);
                                let p2_in = rect.contains(p2_pos);

                                // Names the peer at the end of a highlighted link when that peer is off
                                // screen: placed where the link leaves the viewport (inset 60 px),
                                // rotated along the link and flipped so it never reads upside down.
                                let draw_text = |is_target: bool, inside: egui::Pos2, outside: egui::Pos2, name: &str| {
                                    let bounds = rect.shrink(60.0);
                                    let mut t = 1.0_f32;
                                    let dir_x = outside.x - inside.x;
                                    let dir_y = outside.y - inside.y;

                                    if dir_x > 0.0 { t = t.min((bounds.max.x - inside.x) / dir_x); }
                                    else if dir_x < 0.0 { t = t.min((bounds.min.x - inside.x) / dir_x); }

                                    if dir_y > 0.0 { t = t.min((bounds.max.y - inside.y) / dir_y); }
                                    else if dir_y < 0.0 { t = t.min((bounds.min.y - inside.y) / dir_y); }

                                    t = t.clamp(0.0, 1.0);

                                    // Calculate center of text
                                    let text_center = inside + (outside - inside) * t;
                                    let vec = outside - inside;
                                    let length = vec.length();
                                    if length < 10.0 { return; }
                                    let dir = vec / length;

                                    let (angle, text_dir) = if dir.x >= 0.0 {
                                        (dir.angle(), dir)
                                    } else {
                                        (dir.angle() + std::f32::consts::PI, -dir)
                                    };

                                    let text = if is_target {
                                        if dir_x < 0.0 { format!("{}<-", name) } else { format!("->{}", name) }
                                    } else {
                                        if dir_x < 0.0 { format!("{}->", name) } else { format!("<-{}", name) }
                                    };

                                    let galley = ui.painter().layout_no_wrap(
                                        text,
                                        egui::FontId::proportional(14.0),
                                        egui::Color32::WHITE,
                                    );

                                    let up_vector = egui::vec2(text_dir.y, -text_dir.x);
                                    let pos = text_center
                                        - text_dir * (galley.size().x / 2.0)
                                        + up_vector * (galley.size().y + 2.0);

                                    let mut shape = egui::epaint::TextShape::new(pos, galley, egui::Color32::WHITE);
                                    shape.angle = angle;
                                    for dx in [-1.0, 0.0, 1.0] {
                                        for dy in [-1.0, 0.0, 1.0] {
                                            if dx == 0.0 && dy == 0.0 {
                                                continue;
                                            }
                                            let mut outline = shape.clone();
                                            outline.pos += egui::vec2(dx, dy);
                                            outline.override_text_color = Some(egui::Color32::BLACK);
                                            ui.painter().add(outline);
                                        }
                                    }
                                    ui.painter().add(shape);
                                };

                                if selected_nodes.contains(&link.source_id) && !p2_in {
                                    if let Some(target_node) = mesh.get_node(link.target_id) {
                                        draw_text(true, p1_pos, p2_pos, &target_node.name);
                                    }
                                } else if selected_nodes.contains(&link.target_id) && !p1_in
                                    && let Some(source_node) = mesh.get_node(link.source_id) {
                                        draw_text(false, p2_pos, p1_pos, &source_node.name);
                                    }
                            }
                        }
                    }
                    } else if effective_link_view_mode != LinkViewMode::Hidden
                        && (effective_link_view_mode != LinkViewMode::ConnectivityPotential || connectivity_scores.is_some()) {
                        ui.painter().text(response.rect.left_top() + egui::vec2(12.0,36.0),egui::Align2::LEFT_TOP,"Preparing link display…",egui::FontId::proportional(14.0),egui::Color32::WHITE);
                    }

                    // The height study's links, drawn whatever the link view mode because the
                    // study asked for them. Endpoints are where the radios were when it ran.
                    if let Some(study) = self.height_study.map_links() {
                        for link in &study.links {
                            let project = |(lat, lon): (f64, f64)| projector.project(Position::new(lon, lat)).to_pos2();
                            if let Some(geom) = directional_link_geometry(project(link.from), project(link.to), 7.0, 7.0, ui.painter().clip_rect(), None) {
                                for (width, color) in [
                                    (LINK_BASE_STROKE_WIDTH + 2.0, egui::Color32::from_black_alpha(150)),
                                    (LINK_BASE_STROKE_WIDTH, link.change.color()),
                                ] {
                                    paint_directional_link_geometry(ui.painter(), &geom, egui::Stroke::new(width, color));
                                }
                            }
                        }
                    }

                    // Two nodes with no computed link between them would otherwise
                    // show nothing at all, leaving no way to see *how far* the pair
                    // is from connecting. A provisional path is drawn instead: same
                    // fade margin sampling a real link's evaluation overlay uses,
                    // but dashed and unlabelled by an arrow so it cannot be mistaken
                    // for part of the network. It exists only while the pair is
                    // selected.
                    if effective_link_view_mode != LinkViewMode::Hidden
                        && let Some((preview_src, preview_dst)) = preview_link_pair {
                        let endpoints = mesh
                            .get_node(preview_src)
                            .zip(mesh.get_node(preview_dst))
                            .map(|(src, dst)| [(src.lat, src.lon), (dst.lat, dst.lon)]);

                        if let Some(endpoints) = endpoints {
                            if !self
                                .link_inspection.preview_link_eval
                                .as_ref()
                                .is_some_and(|eval| eval.matches(preview_src, preview_dst, endpoints))
                                && let (Some(n_src), Some(n_dst)) =
                                    (mesh.resolve_node(preview_src), mesh.resolve_node(preview_dst))
                            {
                                // Both nodes resolving is only a precondition for requesting a fresh
                                // preview evaluation (done after the map closure); the values are unused.
                                let _ = (n_src, n_dst);
                                trigger_preview = true;
                            }

                            if let Some(eval) = self.link_inspection.preview_link_eval.as_ref() {
                                // The samples start one step in from the source, so
                                // the source node itself anchors the first segment.
                                let mut screen_points = vec![(
                                    projector
                                        .project(Position::new(endpoints[0].1, endpoints[0].0))
                                        .to_pos2(),
                                    snr_color(eval.points.first().map(|(_, snr)| *snr).unwrap_or(0.0)),
                                )];
                                screen_points.extend(eval.points.iter().map(|(geo, snr)| {
                                    (projector.project(*geo).to_pos2(), snr_color(*snr))
                                }));

                                // A dark casing under the dashes keeps them legible
                                // over bright terrain, exactly as real links get.
                                let casing: Vec<(egui::Pos2, egui::Color32)> = screen_points
                                    .iter()
                                    .map(|(pos, _)| (*pos, egui::Color32::from_black_alpha(150)))
                                    .collect();
                                paint_dashed_polyline(
                                    ui.painter(),
                                    &casing,
                                    PREVIEW_LINK_STROKE_WIDTH + 2.0,
                                );
                                paint_dashed_polyline(
                                    ui.painter(),
                                    &screen_points,
                                    PREVIEW_LINK_STROKE_WIDTH,
                                );

                                // Hit-tested against the same 6 px reach as a real
                                // link, and only after them, so an overlapping real
                                // link always wins the hover.
                                if let Some(hover) = hover_pos
                                    && !pointer_over_node
                                {
                                    let distance = screen_points
                                        .windows(2)
                                        .map(|segment| {
                                            distance_point_to_segment(hover, segment[0].0, segment[1].0)
                                        })
                                        .fold(f32::MAX, f32::min);
                                    if distance < 6.0 && distance < closest_link_dist {
                                        new_hovered_link =
                                            Some((preview_src, preview_dst));
                                        hovering_preview_link = true;
                                    }
                                }
                            }
                        }
                    }

                    *hovered_link = if tile_manager_active { None } else { new_hovered_link };
                    self.link_inspection.hovered_link_is_preview = !tile_manager_active && hovering_preview_link;
                    if !pointer_over_node && let Some((src_id, dst_id)) = hovered_link {
                        let l1_link = mesh.directed_link(*src_id, *dst_id);
                        let l2_link = mesh.directed_link(*dst_id, *src_id);

                        let layer_id = egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("link_hover"));
                        if show_map_tooltips {
                            show_tooltip_at_pointer(ui.ctx(), layer_id, egui::Id::new("link_hover_id"), |ui| {
                            ui.style_mut().override_text_style = Some(egui::TextStyle::Monospace);
                            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                            if hovering_preview_link
                                && let (Some(n1), Some(n2)) = (mesh.get_node(*src_id), mesh.get_node(*dst_id))
                            {
                                let dist = crate::engine::terrain::haversine_distance_m(n1.lat, n1.lon, n2.lat, n2.lon);
                                let margin = self
                                    .link_inspection.preview_link_eval
                                    .as_ref()
                                    .and_then(|eval| eval.fade_margin_db())
                                    .unwrap_or(f64::NAN);
                                ui.label(format!("{} -- {}: {:5.1} dB | Dist: {}", n1.name, n2.name, margin, self.unit_system.distance(dist)));
                                ui.label("Not a network link: this pair falls below the viable");
                                ui.label("threshold, so the path is drawn only to show how close");
                                ui.label("the two selected nodes come to connecting.");
                                if advanced {
                                    ui.label("Path colors keep the requested model and reuse cached LiDAR.");
                                }
                            }
                            if let (Some(link), Some(n1), Some(n2)) = (l1_link, mesh.get_node(*src_id), mesh.get_node(*dst_id)) {
                                let dist = crate::engine::terrain::haversine_distance_m(n1.lat, n1.lon, n2.lat, n2.lon);
                                if advanced {
                                    let fort = self.link_display.fortuity_scale.score(dist, link.snr_db);
                                    ui.label(format!("{} -> {}: {:5.1} dB | Dist: {} | Fortuity: {:.2}", n1.name, n2.name, link.snr_db, self.unit_system.distance(dist), fort));
                                } else {
                                    ui.label(format!("{} -> {}: {:5.1} dB | Dist: {}", n1.name, n2.name, link.snr_db, self.unit_system.distance(dist)));
                                }
                            }
                            if let (Some(link), Some(n1), Some(n2)) = (l2_link, mesh.get_node(*dst_id), mesh.get_node(*src_id)) {
                                let dist = crate::engine::terrain::haversine_distance_m(n1.lat, n1.lon, n2.lat, n2.lon);
                                if advanced {
                                    let fort = self.link_display.fortuity_scale.score(dist, link.snr_db);
                                    ui.label(format!("{} -> {}: {:5.1} dB | Dist: {} | Fortuity: {:.2}", n1.name, n2.name, link.snr_db, self.unit_system.distance(dist), fort));
                                } else {
                                    ui.label(format!("{} -> {}: {:5.1} dB | Dist: {}", n1.name, n2.name, link.snr_db, self.unit_system.distance(dist)));
                                }
                            }
                            if effective_link_view_mode == LinkViewMode::ConnectivityPotential {
                                if let Some(value) = connectivity_scores.as_ref().and_then(|scores|scores.link(*src_id,*dst_id)) {
                                    ui.label(format!("Connectivity potential: {:.2} | sides {:.2} / {:.2}",value.score,value.side_a,value.side_b));
                                    ui.label("Cycle-safe two-way connection credits; sides ordered by node ID.");
                                } else { ui.label("Connectivity potential is updating or this pair is not two-way viable."); }
                            }
                        });
                        }

                        // Selecting the provisional link would clear the two-node
                        // selection that produced it, so it would vanish under the
                        // click. It already shows its own fade margin, so a click
                        // simply leaves the selection alone.
                        if response.clicked() && !hovering_preview_link && !any_picker_active {
                            *selected_link = Some((*src_id, *dst_id));
                            selected_nodes.clear();
                            // Drop the old overlay; the app recomputes it for the new selection
                            // (using resolve_node, so system-profile defaults are merged in).
                            *selected_link_eval = None;
                        }
                    }

                    if let Some((sel_src, sel_dst)) = selected_link
                        && let Some(eval_points) = selected_link_eval {
                            // Shift the overlay to the side of the link's arrow so it's clear which
                            // direction is being shown, instead of sitting centered on the link.
                            let overlay_offset = if let (Some(src), Some(dst)) =
                                (mesh.get_node(*sel_src), mesh.get_node(*sel_dst))
                            {
                                let sp1 = projector.project(Position::new(src.lon, src.lat)).to_pos2();
                                let sp2 = projector.project(Position::new(dst.lon, dst.lat)).to_pos2();
                                let vec = sp2 - sp1;
                                let length = vec.length();
                                if length > 1.0 {
                                    let dir = vec / length;
                                    egui::vec2(-dir.y, dir.x) * LINK_OVERLAY_OFFSET_PX
                                } else {
                                    egui::Vec2::ZERO
                                }
                            } else {
                                egui::Vec2::ZERO
                            };

                            let mut prev_pt: Option<egui::Pos2> = None;
                            for (geo, snr) in eval_points {
                                let pt = projector.project(*geo).to_pos2() + overlay_offset;
                                if let Some(prev) = prev_pt {
                                    ui.painter().line_segment(
                                        [prev, pt],
                                        egui::Stroke::new(LINK_OVERLAY_STROKE_WIDTH, snr_color(*snr)),
                                    );
                                }
                                prev_pt = Some(pt);
                            }
                        }
                } else if *view_mode == ViewMode::Vulnerability {
                    // In vulnerability view, maybe just draw links very faint
                    for link in mesh.links() {
                        if let (Some(src), Some(dst)) = (
                            mesh.get_node(link.source_id),
                            mesh.get_node(link.target_id),
                        ) {
                            let p1 = projector.project(Position::new(src.lon, src.lat));
                            let p2 = projector.project(Position::new(dst.lon, dst.lat));
                            ui.painter().line_segment(
                                [egui::pos2(p1.x, p1.y), egui::pos2(p2.x, p2.y)],
                                egui::Stroke::new(1.0, egui::Color32::from_white_alpha(30)),
                            );
                        }
                    }
                }

                // Independent paths: the best route solid, alternates dashed.
                if let Some(paths) = independent_paths.as_deref() {
                    let colors = [
                        egui::Color32::YELLOW,
                        egui::Color32::CYAN,
                        egui::Color32::GREEN,
                    ];
                    for (i, (_cost, _overlap, path)) in paths.iter().enumerate() {
                        let color = colors[i % colors.len()];
                        let width = if i == 0 { 4.0 } else { 2.0 };
                        let dash_length = if i == 0 { 0.0 } else { 10.0 };

                        for window in path.windows(2) {
                            if let (Some(src), Some(dst)) =
                                (mesh.resolve_node(window[0]), mesh.resolve_node(window[1]))
                            {
                                let p1 =
                                    projector.project(Position::new(src.lon, src.lat));
                                let p2 =
                                    projector.project(Position::new(dst.lon, dst.lat));

                                if dash_length > 0.0 {
                                    // simple dashed line approximation for visual flair
                                    ui.painter().line_segment(
                                        [egui::pos2(p1.x, p1.y), egui::pos2(p2.x, p2.y)],
                                        egui::Stroke::new(width, color.linear_multiply(0.5)),
                                    );
                                } else {
                                    ui.painter().line_segment(
                                        [egui::pos2(p1.x, p1.y), egui::pos2(p2.x, p2.y)],
                                        egui::Stroke::new(width, color),
                                    );
                                }
                            }
                        }
                    }
                }

                // Draw temporary evaluated link profile text and line
                if let Some((src_id, dst_id, loss_cache)) = evaluate_link
                    && let (Some(src), Some(dst)) = (mesh.resolve_node(*src_id), mesh.resolve_node(*dst_id)) {
                        let p1 = projector.project(Position::new(src.lon, src.lat));
                        let p2 = projector.project(Position::new(dst.lon, dst.lat));
                        ui.painter().line_segment(
                            [egui::pos2(p1.x, p1.y), egui::pos2(p2.x, p2.y)],
                            egui::Stroke::new(3.0, egui::Color32::RED),
                        );

                        let mid = egui::pos2((p1.x + p2.x) / 2.0, (p1.y + p2.y) / 2.0);

                        let loss_text = match loss_cache.as_ref() {
                            Some(eval) => format!("Loss: {:.1} dB", eval.path_loss_db),
                            None => "Evaluating...".to_string(),
                        };

                        ui.painter().text(
                            mid,
                            egui::Align2::CENTER_BOTTOM,
                            loss_text,
                            egui::FontId::default(),
                            egui::Color32::WHITE,
                        );
                        let badge = loss_cache
                            .as_ref()
                            .map(|eval| eval.provenance.badge())
                            .unwrap_or_default();
                        if !badge.is_empty() {
                            ui.painter().text(
                                mid,
                                egui::Align2::CENTER_TOP,
                                badge,
                                egui::FontId::proportional(11.0),
                                egui::Color32::LIGHT_GRAY,
                            );
                        }
                    }

                // --- Nodes ---
                let nodes: Vec<_> = mesh.nodes().collect();
                let hop_key = crate::app::hop_distance::active_source(
                    effective_icon_view, effective_merge_mode, selected_nodes,
                ).map(|source| crate::app::hop_distance::HopKey::new(
                    mesh, &self.network_document, source, self.global_snr_threshold,
                ));
                let hop_frame = self.graph_display.hop_distance_cache.frame(hop_key, mesh, ui.ctx());
                if hop_frame.pending() {
                    ui.painter().text(
                        response.rect.left_top() + egui::vec2(12.0, 12.0),
                        egui::Align2::LEFT_TOP,
                        "Updating hop distances…",
                        egui::FontId::proportional(14.0),
                        egui::Color32::WHITE,
                    );
                }

                let graph_color_key = crate::app::graph_colors::GraphColorKey::for_frame(
                    mesh, &self.network_document, effective_palette,
                    selected_nodes, self.global_snr_threshold,
                );
                let graph_colors = self.graph_display.graph_color_cache.frame(graph_color_key, mesh, ui.ctx());
                if graph_colors.pending() {
                    ui.painter().text(
                        response.rect.left_top() + egui::vec2(12.0, 12.0),
                        egui::Align2::LEFT_TOP,
                        "Updating connectivity colors…",
                        egui::FontId::proportional(14.0),
                        egui::Color32::WHITE,
                    );
                }

                if effective_palette == EffectivePalette::HarmonicConnectivity && connectivity_scores.is_none() {
                    ui.painter().text(response.rect.left_top()+egui::vec2(12.0,12.0),egui::Align2::LEFT_TOP,"Updating harmonic connectivity…",egui::FontId::proportional(14.0),egui::Color32::WHITE);
                }

                // In Best Unit mode the coverage owner colors identify the nodes, so pips and
                // labels both draw from them. Until a run finishes there are no assignments
                // yet; the nodes queued for the next one take provisional palette slots in the
                // same sorted-ID order the coloring pass walks.
                let best_unit_mode = effective_palette == EffectivePalette::Owners;
                let best_unit_palette = self.coverage_display.best_unit_palette.clone();
                let best_unit_pending_ids: Vec<crate::graph::models::NodeId> = if best_unit_mode {
                    let mut pending: Vec<crate::graph::models::NodeId> = selected_nodes
                        .iter()
                        .filter(|id| { mesh.get_node(**id)
                                .is_some_and(|node| node.enabled && !node.hidden)
                        })
                        .cloned()
                        .collect();
                    if let Some(crate::app::DraggingNodeState { id: dragging_id, .. }) = dragging_node.as_ref()
                        && !selected_nodes.contains(dragging_id)
                        && let Some(node) = mesh.get_node(*dragging_id)
                        && node.enabled
                        && !node.hidden
                    {
                        pending.push(*dragging_id);
                    }
                    pending.sort();
                    pending
                } else {
                    Vec::new()
                };

                let site_finder_range = if effective_palette == EffectivePalette::SiteFinder {
                    let is_visible_only =
                        effective_icon_view == crate::app::NodeIconView::SiteFinderVisible;
                    let mut min_score = f32::MAX;
                    let mut max_score = f32::MIN;
                    let mut score_map = std::collections::HashMap::new();

                    for node in &nodes {
                        if node.hidden
                            || !node.enabled
                            || node.node_type == crate::graph::models::NodeType::Marker
                        {
                            continue;
                        }
                        if is_visible_only {
                            let sp = projector.project(Position::new(node.lon, node.lat));
                            if !response.rect.contains(egui::pos2(sp.x, sp.y)) {
                                continue;
                            }
                        }
                        if let Some(breakdown) = self
                            .graph_display.site_score_cache
                            .get(effective_icon_view.is_population(), node.id)
                            && breakdown.calculation.is_some()
                        {
                            score_map.insert(node.id, breakdown.score);
                            min_score = min_score.min(breakdown.score);
                            max_score = max_score.max(breakdown.score);
                        }
                    }

                    if !score_map.is_empty() {
                        Some((score_map, min_score, max_score))
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some(report) = &field_preview {
                    paint_residuals(ui, response.rect, projector, report, hover_pos.filter(|_| show_map_tooltips && !pointer_over_node));
                }

                // Imported Waev stations are a temporary observation layer, not network nodes.
                // Latitude-sorted storage bounds work to the visible map latitude range.
                if let Some(dataset) = &waev_preview {
                    paint_waev_stations(ui, response.rect, projector, dataset.map_stations(), hover_pos.filter(|_| show_map_tooltips), pointer_over_node);
                }

                // Paint below all symbols. Resolving here follows inherited cuts and
                // live target locks, just like the link calculation.
                if selected_nodes.len() == 1
                    && let Some(id) = selected_nodes.iter().next()
                    && let Some(node) = mesh.get_node(*id)
                    && node_visible(node)
                    && let Some(radio) = mesh.resolve_node(*id)
                    && let Some(pattern) = &radio.antenna_pattern
                {
                    let center = projector.project(Position::new(node.lon, node.lat));
                    crate::app::ui::rf_settings::patterns::draw(ui, center.to_pos2(), 86., pattern, radio.antenna_azimuth_deg);
                }

                // Keep the few labels needed for traffic above nearby site
                // symbols and replay lines, even in a dense cluster.
                let mut focused_names = Vec::new();
                for node in &nodes {
                    if !node_visible(node) {
                        continue;
                    }

                    let screen_pos = projector.project(Position::new(node.lon, node.lat));
                    let is_selected = selected_nodes.contains(&node.id);
                    let node_label_offset = if traffic_focus { 28.0 } else if is_selected { 16.0 } else { 14.0 };
                    let best_unit_color = if best_unit_mode {
                        best_unit_node_color(
                            &self.coverage_display.best_unit_node_colors,
                            &best_unit_palette,
                            &best_unit_pending_ids,
                            node.id,
                        )
                    } else {
                        None
                    };

                    let mut color = if !node.enabled {
                        egui::Color32::from_gray(100)
                    } else {
                        egui::Color32::RED
                    };

                    if node.enabled && best_unit_mode {
                        // Nodes that own no coverage (or any node when only one is selected,
                        // since a lone unit is colored by fade margin instead) have no owner
                        // color to show, so they read as unclaimed rather than borrowing a
                        // color that means something else.
                        color = match best_unit_color {
                            Some(owner) => {
                                egui::Color32::from_rgb(owner.r(), owner.g(), owner.b())
                            }
                            None => egui::Color32::from_gray(160),
                        };
                    } else if node.enabled {
                        if effective_palette == EffectivePalette::SiteFinder {
                            if let Some((score_map, min_s, max_s)) = &site_finder_range {
                                if let Some(&score) = score_map.get(&node.id) {
                                    color = score_color(site_score_shade(score, *min_s, *max_s));
                                } else {
                                    color = egui::Color32::from_gray(140);
                                }
                            } else {
                                color = egui::Color32::from_gray(140);
                            }
                        } else {
                            color = if effective_palette == EffectivePalette::HopDistance {
                                hop_frame.color(node.id)
                            } else if effective_palette == EffectivePalette::HarmonicConnectivity {
                                connectivity_scores.as_ref().and_then(|scores|scores.normalized_node(node.id)).map_or(egui::Color32::from_gray(140), score_color)
                            } else {
                                graph_colors.color(node.id)
                            };
                        }
                    }

                    if node.node_type == crate::graph::models::NodeType::Marker {
                        let bg_color = egui::Color32::from_rgb(40, 40, 40);
                        ui.painter().circle_filled(
                            egui::pos2(screen_pos.x, screen_pos.y),
                            6.0,
                            bg_color,
                        );
                        ui.painter().circle_stroke(
                            egui::pos2(screen_pos.x, screen_pos.y),
                            7.0,
                            egui::Stroke::new(1.0, egui::Color32::WHITE),
                        );
                        // Marker icon will be drawn here if applicable
                        if let Some(icon) = node.marker_icon {
                            let icon_text = icon.icon_text();
                            let galley = ui.painter().layout_no_wrap(
                                icon_text.to_string(),
                                egui::FontId::proportional(10.0),
                                egui::Color32::WHITE,
                            );
                            let text_pos = egui::pos2(
                                screen_pos.x - galley.size().x / 2.0,
                                screen_pos.y - galley.size().y / 2.0,
                            );
                            ui.painter().galley(text_pos, galley, egui::Color32::WHITE);
                        }
                    } else {
                        let radius = if is_selected { 8.0 } else { 6.0 };
                        let outline_width = if is_selected { 2.5 } else { 1.0 };
                        let work = node_work.status(&node.id);

                        if let Some(status) = work {
                            // A busy node is drawn as a ring rather than a
                            // disc, so it reads as "no answer yet" instead of
                            // an answer that happens to be empty.
                            draw_busy_donut(
                                ui,
                                egui::pos2(screen_pos.x, screen_pos.y),
                                radius,
                                color,
                                status,
                            );
                        } else {
                            ui.painter().circle_filled(
                                egui::pos2(screen_pos.x, screen_pos.y),
                                radius,
                                color,
                            );
                            ui.painter().circle_stroke(
                                egui::pos2(screen_pos.x, screen_pos.y),
                                radius + 1.0,
                                egui::Stroke::new(outline_width, egui::Color32::BLACK),
                            );
                        }

                        // Draw Vulnerability Halos
                        if *view_mode == ViewMode::Vulnerability && node.enabled
                            && let Some(&score) = centrality_cache.get(&node.id)
                                && score > 0 {
                                    let halo_radius = radius + (score as f32) * 2.0;
                                    ui.painter().circle_filled(
                                        egui::pos2(screen_pos.x, screen_pos.y),
                                        halo_radius,
                                        egui::Color32::from_rgba_unmultiplied(255, 100, 0, 100),
                                    );
                                }
                    }

                    // Optional group badge ring around the node marker.
                    if let Some(rgba) = node
                        .groups
                        .iter()
                        .filter_map(|gid| mesh.get_group(gid).and_then(|g| g.color))
                        .next()
                    {
                        let base_radius = if node.node_type == crate::graph::models::NodeType::Marker {
                            7.0
                        } else if is_selected {
                            9.0
                        } else {
                            7.0
                        };
                        let ring_color = egui::Color32::from_rgba_unmultiplied(
                            rgba[0], rgba[1], rgba[2], rgba[3],
                        );
                        ui.painter().circle_stroke(
                            egui::pos2(screen_pos.x, screen_pos.y),
                            base_radius + 2.5,
                            egui::Stroke::new(2.0, ring_color),
                        );
                    }

                    // Draw Node Names
                    let named = self.node_name_view != NodeNameView::IconOnly &&
                        (!traffic_focus || is_selected || hovered_node == Some(node.id) || traffic_labels.contains(&node.id));
                    if named {
                        let display_name = if self.node_name_view == NodeNameView::FullNames {
                            node.active_name().to_string()
                        } else {
                            node.short_string(&self.shortname)
                        };

                        let mut text_color = egui::Color32::WHITE;
                        let bg_color = if let Some(color) = best_unit_color {
                            text_color = crate::app::ui::label_text_color(color);
                            color
                        } else {
                            egui::Color32::from_black_alpha(180)
                        };

                        let font_id = egui::FontId::proportional(if traffic_focus { 14.0 } else { 12.0 });
                        let galley = ui.painter().layout_no_wrap(
                            display_name.to_string(),
                            font_id,
                            text_color,
                        );

                        let label_offset = if node.node_type == crate::graph::models::NodeType::Marker {
                            14.0
                        } else {
                            node_label_offset
                        };
                        let text_rect = egui::Rect::from_center_size(
                            egui::pos2(screen_pos.x, screen_pos.y + label_offset),
                            galley.size()
                        );

                        if traffic_focus {
                            let rect = if text_rect.bottom() > response.rect.bottom() {
                                text_rect.translate(egui::vec2(0., -2. * label_offset))
                            } else {
                                text_rect
                            };
                            focused_names.push((rect, galley, bg_color, text_color));
                        } else {
                            ui.painter().rect_filled(text_rect.expand(2.0), 2.0, bg_color);
                            ui.painter().galley(text_rect.left_top(), galley, text_color);
                        }
                    }

                    if let Some(status) = node_work.status(&node.id) {
                        // Below the name when there is one, so the two do not
                        // overlap on a dense map.
                        let offset = if named {
                            node_label_offset + 12.0
                        } else {
                            12.0
                        };
                        draw_work_badge(
                            ui,
                            egui::pos2(screen_pos.x, screen_pos.y),
                            offset,
                            status,
                        );
                    }
                }

                // --- Node Range Circles ---
                let ring_view = rings::RingView {
                    projector,
                    units: self.unit_system,
                    mesh,
                    expanded_ranges: &self.coverage_run.adaptive.published_ranges,
                };
                ring_view.circles(ui, &nodes, &mut self.graph_display.circle_cache);
                ring_view.limits(ui, &nodes, selected_nodes, &mut self.graph_display.range_ring_cache,
                    self.coverage_settings.range_m,
                    response.hover_pos().filter(|_| !pointer_over_node && show_map_tooltips));

                // --- Tile Manager Mode ---
                // Drawn over the network layers: in this mode the tiles are the
                // subject, and they are what a click acts on.
                if tile_manager_active {
                    self.tile_manager.sync(terrain_manager, ui.ctx());
                    crate::app::ui::tile_manager::draw_and_handle_clicks(
                        &mut self.tile_manager,
                        ui,
                        response,
                        projector,
                    );
                }

                let is_primary_down = ui.input(|i| i.pointer.button_down(egui::PointerButton::Primary));
                let ruler_edit = ruler::edit(
                    ui, response, projector, ruler_points, ruler_anchor_press,
                    !tile_manager_active && !any_picker_active,
                );
                let ruler_consumed_pointer = ruler_edit != ruler::Edit::None;
                ruler_profile_refresh |= ruler_edit == ruler::Edit::Changed;
                ruler::paint(ui.painter(), projector, ruler_points, self.unit_system);

                // Shift+drag moves a node (plain drag pans the map). The node is moved live in the
                // mesh; a (GPU) coverage preview is requested only when it enters a new coverage hex, and
                // the full recalculation (with the start position, for undo) runs on release.
                let (has_shift, has_ctrl) = ui.input(|i| (i.modifiers.shift, i.modifiers.ctrl));
                // Nodes are not draggable in Tile Manager mode: nothing about a
                // node responds to the pointer while tiles own it.
                let is_dragging = node_access.edit_nodes
                    && !tile_manager_active
                    && !any_picker_active
                    && is_primary_down
                    && !ruler_consumed_pointer
                    && (dragging_node.is_some() || (has_shift && !has_ctrl && lasso_points.is_none()));

                if is_dragging {
                    if let Some(pos) = ui.input(|i| i.pointer.latest_pos()) {
                        let pointer_vec2 = pos.to_vec2();
                        if dragging_node.is_none()
                            && let Some(press) = ui.input(|i| i.pointer.press_origin())
                            && response.is_pointer_button_down_on()
                            && let Some(node) = nearest_map_node(
                                mesh.nodes().filter(|node| node_visible(node)), projector, press, 20.0,
                            ) {
                                    // The coverage on screen was computed for this node where it
                                    // started, if it is part of a finished run. Previews wait until
                                    // the node leaves that cell.
                                    let visible = (drag_has_visible_coverage
                                        && selected_nodes.contains(&node.id))
                                    .then_some((node.lat, node.lon));
                                    *dragging_node = Some(crate::app::DraggingNodeState {
                                        id: node.id,
                                        start_lat: node.lat,
                                        start_lon: node.lon,
                                        last_hex: None,
                                        preview: crate::app::drag_preview::DragPreview::starting_on(
                                            visible,
                                        ),
                                    });
                        }

                        if let Some(crate::app::DraggingNodeState {
                            id,
                            last_hex,
                            preview,
                            ..
                        }) = dragging_node.as_mut()
                        {
                            let geo_pos = projector.unproject(pointer_vec2);
                            if let Some(mut n) = mesh.get_node(*id).cloned()
                                && ((n.lat - geo_pos.y()).abs() > 1e-6 || (n.lon - geo_pos.x()).abs() > 1e-6) {
                                    n.lat = geo_pos.y();
                                    n.lon = geo_pos.x();

                                    let hex_res_m = self.coverage_settings.hex_resolution_m.max(10.0);
                                    let current_hex =
                                        crate::engine::site_finder::latlon_to_hex_global(
                                            n.lat,
                                            n.lon,
                                            hex_res_m,
                                        );

                                    if last_hex.as_ref() != Some(&current_hex) {
                                        *last_hex = Some(current_hex);
                                        trigger_preview = true;
                                    }
                                    if preview.needs_preview((n.lat, n.lon), drag_cell_m) {
                                        trigger_coverage_preview = true;
                                    }

                                    mesh.update_node(*id, n);
                                }
                        }
                    }
                } else {
                    if let Some(drag) = dragging_node.take() && node_access.edit_nodes {
                        recalc_after_drag = Some((drag.id, drag.start_lat, drag.start_lon));
                    }
                }

                // --- Lasso Selection Interaction & Drawing ---
                // Ctrl+drag draws a screen-space polygon (points thinned to 2 px); on release it
                // selects nodes (or tiles, in Tile Manager mode) inside it, Shift appending.
                if lasso_points.is_none() {
                    if has_ctrl && is_primary_down && dragging_node.is_none()
                        && !ruler_consumed_pointer && !any_picker_active
                        && response.is_pointer_button_down_on()
                        && let Some(pos) = ui.input(|i| i.pointer.press_origin()) {
                            *lasso_points = Some(vec![pos]);
                        }
                } else {
                    if is_primary_down {
                        if let Some(points) = lasso_points.as_mut()
                            && let Some(pos) = ui.input(|i| i.pointer.latest_pos()) {
                                let should_push = match points.last() {
                                    Some(&last_pt) => (last_pt - pos).length() > 2.0,
                                    None => true,
                                };
                                if should_push {
                                    points.push(pos);
                                }
                            }
                    } else {
                        if let Some(points) = lasso_points.take()
                            && points.len() >= 3 {
                                let append = ui.input(|i| i.modifiers.shift);
                                if tile_manager_active {
                                    self.tile_manager.select_in_polygon(points, append, projector);
                                    // The highlight is painted from a selection
                                    // this frame's draw pass has already missed.
                                    ui.ctx().request_repaint();
                                } else {
                                    if !append {
                                        selected_nodes.clear();
                                    }
                                    for node in mesh.nodes().filter(|node| node_visible(node)) {
                                        let screen_pos = projector.project(Position::new(node.lon, node.lat)).to_pos2();
                                        if is_point_in_polygon(screen_pos, &points) {
                                            selected_nodes.insert(node.id);
                                        }
                                    }
                                    if show_amateur_overlay {
                                        let geographic_polygon = points
                                            .iter()
                                            .map(|point| {
                                                let position = projector.unproject(point.to_vec2());
                                                (position.y(), position.x())
                                            })
                                            .collect();
                                        amateur_lasso_request =
                                            Some((geographic_polygon, append));
                                    }
                                }
                            }
                    }
                }

                if let Some(points) = lasso_points.as_ref()
                    && points.len() >= 2 {
                        let stroke = egui::Stroke::new(2.0, egui::Color32::from_rgb(0, 191, 255));
                        if points.len() >= 3 {
                            ui.painter().add(egui::Shape::convex_polygon(
                                points.clone(),
                                egui::Color32::from_rgba_unmultiplied(0, 191, 255, 30),
                                egui::Stroke::NONE,
                            ));
                            ui.painter().add(egui::Shape::closed_line(
                                points.clone(),
                                stroke,
                            ));
                        } else {
                            ui.painter().line_segment([points[0], points[1]], stroke);
                        }
                    }

                // Packet Delivery interactive origin pick / target pick / circle drawing.
                if !tile_manager_active
                    && packet_delivery_interaction
                        != crate::app::packet_delivery::PacketMapInteraction::None
                    && ui.input(|i| i.key_pressed(egui::Key::Escape))
                {
                    packet_cancel_interaction_request = true;
                }

                let mut live_preview_circle: Option<(f64, f64, f64)> = None;
                if !tile_manager_active
                    && !packet_cancel_interaction_request
                    && !ruler_consumed_pointer
                    && !has_ctrl
                    && packet_delivery_interaction
                        != crate::app::packet_delivery::PacketMapInteraction::None
                {
                    use crate::app::packet_delivery::PacketMapInteraction;
                    match packet_delivery_interaction {
                        PacketMapInteraction::None => {}
                        PacketMapInteraction::PickTrafficSender | PacketMapInteraction::PickTrafficRecipient => {
                            if response.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
                            }
                            if !popup_open && !has_shift && response.clicked()
                                && let Some(id) = hovered_node
                            {
                                traffic_pick_request = Some((
                                    packet_delivery_interaction == PacketMapInteraction::PickTrafficSender,
                                    id,
                                ));
                            }
                        }
                        PacketMapInteraction::PickOrigin => {
                            if response.clicked()
                                && let Some(pos) = response.interact_pointer_pos()
                            {
                                let geo = projector.unproject(pos.to_vec2());
                                packet_pick_origin_request = Some((geo.y(), geo.x()));
                            }
                        }
                        PacketMapInteraction::PickTargetPoint => {
                            if response.clicked()
                                && let Some(pos) = response.interact_pointer_pos()
                            {
                                let geo = projector.unproject(pos.to_vec2());
                                packet_pick_target_request = Some((geo.y(), geo.x()));
                            }
                        }
                        PacketMapInteraction::DrawTargetCircle { center, dragging } => {
                            let pointer_pos = ui.input(|i| i.pointer.latest_pos());
                            match (center, dragging) {
                                (None, _) => {
                                    if response.is_pointer_button_down_on()
                                        && is_primary_down
                                        && let Some(press) = ui.input(|i| i.pointer.press_origin())
                                        && let Some(latest) = pointer_pos
                                    {
                                        let c_geo = projector.unproject(press.to_vec2());
                                        let c_lat = c_geo.y();
                                        let c_lon = c_geo.x();
                                        if (latest - press).length() >= 8.0 {
                                            let e_geo = projector.unproject(latest.to_vec2());
                                            let r_m = crate::engine::terrain::haversine_distance_m(
                                                c_lat,
                                                c_lon,
                                                e_geo.y(),
                                                e_geo.x(),
                                            )
                                            .clamp(50.0, 200_000.0);
                                            packet_draw_circle_state_request = Some(
                                                PacketMapInteraction::DrawTargetCircle {
                                                    center: Some((c_lat, c_lon)),
                                                    dragging: true,
                                                },
                                            );
                                            live_preview_circle = Some((c_lat, c_lon, r_m));
                                        }
                                    } else if response.clicked()
                                        && let Some(pos) = response.interact_pointer_pos()
                                    {
                                        let c_geo = projector.unproject(pos.to_vec2());
                                        let (c_lat, c_lon) = (c_geo.y(), c_geo.x());
                                        packet_draw_circle_state_request = Some(
                                            PacketMapInteraction::DrawTargetCircle {
                                                center: Some((c_lat, c_lon)),
                                                dragging: false,
                                            },
                                        );
                                        live_preview_circle =
                                            Some((c_lat, c_lon, packet_circle_default_radius));
                                    }
                                }
                                (Some((c_lat, c_lon)), true) => {
                                    if is_primary_down && let Some(latest) = pointer_pos {
                                        let e_geo = projector.unproject(latest.to_vec2());
                                        let r_m = crate::engine::terrain::haversine_distance_m(
                                            c_lat,
                                            c_lon,
                                            e_geo.y(),
                                            e_geo.x(),
                                        )
                                        .clamp(50.0, 200_000.0);
                                        live_preview_circle = Some((c_lat, c_lon, r_m));
                                    } else if !is_primary_down {
                                        let r_m = pointer_pos
                                            .map(|latest| {
                                                let e_geo = projector.unproject(latest.to_vec2());
                                                crate::engine::terrain::haversine_distance_m(
                                                    c_lat,
                                                    c_lon,
                                                    e_geo.y(),
                                                    e_geo.x(),
                                                )
                                                .clamp(50.0, 200_000.0)
                                            })
                                            .unwrap_or(packet_circle_default_radius);
                                        packet_draw_circle_finish_request =
                                            Some((c_lat, c_lon, r_m));
                                    }
                                }
                                (Some((c_lat, c_lon)), false) => {
                                    if let Some(hover) = pointer_pos {
                                        let e_geo = projector.unproject(hover.to_vec2());
                                        let r_m = crate::engine::terrain::haversine_distance_m(
                                            c_lat,
                                            c_lon,
                                            e_geo.y(),
                                            e_geo.x(),
                                        )
                                        .clamp(50.0, 200_000.0);
                                        live_preview_circle = Some((c_lat, c_lon, r_m));
                                        if response.clicked()
                                            && let Some(click_pos) =
                                                response.interact_pointer_pos()
                                        {
                                            let f_geo = projector.unproject(click_pos.to_vec2());
                                            let f_r =
                                                crate::engine::terrain::haversine_distance_m(
                                                    c_lat,
                                                    c_lon,
                                                    f_geo.y(),
                                                    f_geo.x(),
                                                )
                                                .clamp(50.0, 200_000.0);
                                            packet_draw_circle_finish_request =
                                                Some((c_lat, c_lon, f_r));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                if !tile_manager_active
                    && !packet_picker_active
                    && site_target_picker_active
                    && ui.input(|i| i.key_pressed(egui::Key::Escape))
                {
                    site_target_cancel_picking = true;
                }

                if !tile_manager_active
                    && !packet_picker_active
                    && !site_target_cancel_picking
                    && !ruler_consumed_pointer
                    && !has_ctrl
                    && site_target_picker_active
                    && response.clicked()
                    && let Some(pos) = response.interact_pointer_pos()
                {
                    if let Some(id) = nearest_map_node(
                        mesh.nodes().filter(|node| node_visible(node)),
                        projector,
                        pos,
                        10.0,
                    )
                    .map(|node| node.id)
                    {
                        site_target_toggle_node = Some(id);
                    } else {
                        let geo = projector.unproject(pos.to_vec2());
                        site_target_pick_point = Some((geo.y(), super::normalize_lon(geo.x())));
                    }
                }

                if route_picker_active {
                    if response.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
                    }
                    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        route_plan.cancel_pick();
                    } else if !popup_open && !has_ctrl && !has_shift
                        && response.clicked_by(egui::PointerButton::Primary)
                        && let Some(pos) = response.interact_pointer_pos()
                    {
                        let point = projector.unproject(pos.to_vec2());
                        route_plan.place(point.y(), super::normalize_lon(point.x()));
                    }
                }

                // Tile Manager mode has already consumed this click for a tile:
                // nodes, links, markers and Site Finder cells are all inert.
                if !tile_manager_active
                    && !any_picker_active
                    && response.clicked() && !ui.input(|i| i.modifiers.shift)
                    && !ruler_consumed_pointer
                    && let Some(pos) = response.interact_pointer_pos() {
                        if let Some(id) = nearest_map_node(
                            mesh.nodes().filter(|node| node_visible(node)), projector, pos, 10.0,
                        ).map(|node| node.id) {
                            *evaluate_link = None;
                            *selected_link = None;
                            *selected_link_eval = None;
                            if ui.input(|i| i.modifiers.ctrl) {
                                if selected_nodes.contains(&id) {
                                    selected_nodes.remove(&id);
                                } else {
                                    selected_nodes.insert(id);
                                }
                            } else {
                                if node_access.edit_nodes && selected_nodes.contains(&id) && selected_nodes.len() == 1 {
                                    *editing_node =
                                        mesh.get_node(id).map(|n| (id, n.clone(), n.clone()));
                                } else {
                                    selected_nodes.clear();
                                    selected_nodes.insert(id);
                                }
                            }
                        } else if let Some(marker) = hovered_amateur_marker {
                            *evaluate_link = None;
                            *selected_link = None;
                            *selected_link_eval = None;
                            selected_nodes.clear();
                            *editing_node = None;
                            if let Some(license) = marker.single.clone() {
                                amateur_license_click = Some((
                                    license,
                                    ui.input(|i| i.modifiers.ctrl),
                                ));
                            } else {
                                amateur_marker_request = Some((marker.clone(), memory.zoom()));
                            }
                        } else {
                            if !response.dragged() && site_hover.apply_map_click(hovered_link.is_some(), &mut self.site_scan.highlighted_site) {
                                refresh_selected_site = true;
                                // Site Finder hit-testing is geometric rather
                                // than widget-based, preserving reverse paint order.
                                // Clicking the provisional link must not clear the
                                // selection that keeps it on screen.
                                if !self.link_inspection.hovered_link_is_preview {
                                    selected_nodes.clear();
                                }
                                *editing_node = None;
                                if hovered_link.is_none() {
                                    *selected_link = None;
                                    *selected_link_eval = None;
                                    *evaluate_link = None;
                                }
                                if !ruler_points.is_empty()
                                    && site_hover.is_empty_map(hovered_link.is_some())
                                {
                                    let geo_pos = projector.unproject(pos.to_vec2());
                                    ruler_points.push((geo_pos.y(), geo_pos.x()));
                                    ruler_profile_refresh = true;
                                }
                                self.downloads.selected_download_id = None;
                                self.downloads.selected_download_bounds = None;
                                if site_hover.is_empty_map(hovered_link.is_some()) {
                                    clear_amateur_selection = true;
                                }
                            }
                        }
                    }

                let pointer_pos = ui.input(|i| i.pointer.interact_pos());
                if let Some(node) = hovered_node.and_then(|id| mesh.get_node(id))
                    && show_map_tooltips
                {
                    let tooltip_id = egui::Id::new("node_hover");
                    let layer = egui::LayerId::new(egui::Order::Tooltip, tooltip_id);
                    show_tooltip_at_pointer(ui.ctx(), layer, tooltip_id.with("card"), |ui| {
                        detail_rows::layout(ui, 320.0);
                        node_tooltip::identity(
                            ui, mesh, node, &self.shortname, self.unit_system, self.coverage_settings.range_m,
                        );
                        if node.node_type == crate::graph::models::NodeType::Marker {
                            detail_rows::section(ui, "Node score");
                            ui.label("Scores apply to radio nodes");
                        } else if !node.enabled {
                            detail_rows::section(ui, "Node score");
                            ui.label("Score unavailable for disabled radios");
                        } else {
                            match effective_palette {
                                EffectivePalette::Connectivity => node_tooltip::connectivity_health(
                                    ui, mesh, node.id, &graph_colors, self.global_snr_threshold,
                                ),
                                EffectivePalette::HarmonicConnectivity => {
                                    node_tooltip::harmonic_connectivity(ui, connectivity_scores.as_deref(), node.id);
                                }
                                EffectivePalette::HopDistance => node_tooltip::hop_distance(
                                    ui, mesh, &hop_frame, node.id, self.global_snr_threshold,
                                ),
                                EffectivePalette::SiteFinder => {
                                    let rank = site_finder_range.as_ref().and_then(|(scores, _, _)| {
                                        let score = scores.get(&node.id)?;
                                        let higher = scores.values().filter(|other| *other > score).count();
                                        Some((higher + 1, scores.len()))
                                    });
                                    node_tooltip::site_score(
                                        ui,
                                        effective_icon_view,
                                        self.graph_display.site_score_cache
                                            .get(effective_icon_view.is_population(), node.id),
                                        rank,
                                    );
                                }
                                EffectivePalette::Owners => node_tooltip::coverage_owner(
                                    ui, effective_merge_mode,
                                    self.coverage_display.best_unit_node_colors.contains_key(&node.id),
                                    best_unit_pending_ids.binary_search(&node.id).is_ok(),
                                ),
                            }
                        }
                    });
                }

                if context_menu_requested {
                    // Right-clicking a node outside the current selection
                    // retargets the selection onto that node, matching the
                    // left-click convention; right-clicking a node that is
                    // already selected leaves the whole selection intact so the
                    // menu can act on all of it.
                    let target_node = if keyboard_menu {
                        nearest_map_node(mesh.nodes().filter(|node| node_visible(node)), projector, response.rect.center(), 10.0).map(|node| node.id)
                    } else { hovered_node };
                    if let Some(id) = target_node {
                        retarget_node_menu(selected_nodes, id);
                    }
                    self.map_menu.target_node = target_node;
                    let (target_link, target_link_is_preview, capture_site) =
                        resolve_context_menu_target_precedence(
                            target_node,
                            *hovered_link,
                            self.link_inspection.hovered_link_is_preview,
                            keyboard_menu,
                        );
                    self.map_menu.target_link = target_link;
                    self.map_menu.target_link_is_preview = target_link_is_preview;
                    if capture_site {
                        site_hover.capture_menu(
                            &mut self.map_menu.target_result,
                            &mut self.map_menu.site_pending,
                        );
                    } else {
                        self.map_menu.target_result = None;
                        self.map_menu.site_pending = false;
                    }
                    self.map_menu.pointer_pos = if keyboard_menu { Some(response.rect.center()) } else { pointer_pos };
                    self.map_menu.location = target_node
                        .and_then(|id| mesh.get_node(id))
                        .map(|node| Position::new(node.lon, node.lat))
                        .or_else(|| self.map_menu.pointer_pos.map(|pos| projector.unproject(pos.to_vec2())));
                    self.map_menu.hovered_coverage.capture(coverage_source,coverage_cells,coverage_lookup);
                }

                if !tile_manager_active {
                let mut menu = egui::Popup::context_menu(response);
                if keyboard_menu {
                    menu = menu.open_memory(egui::SetOpenCommand::Bool(true));
                }
                if let Some(anchor) = self.map_menu.pointer_pos {
                    menu = menu.at_position(anchor);
                }
                let mut packet_menu_hover = None;
                let mut point_details_env = PointDetailsEnv {
                    advanced,
                    unit_system: self.unit_system,
                    terrain_manager,
                    terrain_queries,
                    land_cover_manager,
                    propagation_settings: &self.radio_settings.propagation_settings,
                    land_cover_config: &self.land_cover_config,
                    coverage_target: self.map_menu.hovered_coverage.lookup(coverage_source, coverage_cells),
                    coverage_cache,
                    packet_overlay_active,
                    height_study_show_impact: self.height_study.show_impact,
                    packet_delivery_last_result: packet_delivery_last_result.as_ref(),
                    missing_terrain_help,
                    point_data_check_request: &mut point_data_check_request,
                };
                if let Some(menu) = menu.show(|ui| {
                    if let Some(id) = self.map_menu.target_node {
                        map_node_action = node_menu::Menu {
                            mesh, selected: selected_nodes, access: node_access,
                            neighbor: self.neighbor_filter,
                            pinned: self.graph_display.independent_paths.pinned().is_some(),
                            route_blocker: route_graph_blocker,
                            path_start: self.map_3d.path_start,
                        }.show(ui, id, &mut packet_menu_hover, |ui, lat, lon| {
                            show_details_at_point_submenu(ui, lat, lon, &mut point_details_env);
                        });
                        return;
                    }
                    let selected_pair: Option<(
                        crate::graph::models::NodeId,
                        crate::graph::models::NodeId,
                    )> = (selected_nodes.len() == 2).then(|| {
                        let mut ids: Vec<crate::graph::models::NodeId> =
                            selected_nodes.iter().copied().collect();
                        ids.sort();
                        (ids[0], ids[1])
                    });
                    let point = self.map_menu.location;
                    let normalized_coords =
                        point.map(|p| (p.y(), super::normalize_lon(p.x())));
                    let mut sections = super::MenuSections::default();

                    {
                        if let Some((src_id, dst_id)) = self.map_menu.target_link {
                            sections.begin(ui);
                            let header = match (mesh.get_node(src_id), mesh.get_node(dst_id)) {
                                (Some(src), Some(dst)) => {
                                    let sep = if self.map_menu.target_link_is_preview {
                                        " ⋯ "
                                    } else {
                                        " ↔ "
                                    };
                                    format!("{}{sep}{}", src.active_name(), dst.active_name())
                                }
                                _ if self.map_menu.target_link_is_preview => {
                                    "Provisional Path".to_string()
                                }
                                _ => "Link".to_string(),
                            };
                            super::menu_header(ui, &header, 32);
                            let hover_text = if self.map_menu.target_link_is_preview {
                                "Open the 2D path profile and propagation details for this path. It is not a viable link. A completed profile is reused; Refresh profile prepares new data."
                            } else {
                                "Open the 2D path profile and propagation details for this link. A completed profile is reused; Refresh profile prepares new data."
                            };
                            if ui
                                .button("Show Link Profile")
                                .on_hover_text(hover_text)
                                .clicked()
                            {
                                evaluate_link_request = Some((src_id, dst_id));
                                ui.close();
                            }
                        } else if advanced
                            && (self.map_menu.site_pending
                                || self.map_menu.target_result.is_some())
                        {
                            sections.begin(ui);
                            super::menu_header(ui, "Site Finder Candidate", 32);
                            if self.map_menu.site_pending {
                                super::menu_note(
                                    ui,
                                    "Site lookup updating — reopen when ready.",
                                    ui.visuals().weak_text_color(),
                                );
                            } else if let Some(res) = self.map_menu.target_result.as_ref() {
                                if let Some(origin) = res.evaluated_origin {
                                    if ui
                                        .button("Review Node at Evaluated Origin…")
                                        .on_hover_text("Open Site Finder to confirm the frozen transmitter radio and create an undoable node at its actual sampled origin.")
                                        .clicked()
                                    {
                                        self.site_scan.highlighted_site = Some(res.clone());
                                        refresh_selected_site = true;
                                        self.site_scan.show_site_finder_window = true;
                                        ui.close();
                                    }
                                    if ui
                                        .button("Copy Evaluated Site Coordinates")
                                        .on_hover_text("Copy the actual transmitter origin evaluated by this candidate scan, rather than the hex center or pointer location.")
                                        .clicked()
                                    {
                                        ui.ctx().copy_text(format!(
                                            "{:.8}, {:.8}",
                                            origin.lat, origin.lon
                                        ));
                                        ui.close();
                                    }
                                } else {
                                    super::menu_note(
                                        ui,
                                        "Evaluated origin unknown (legacy result).",
                                        ui.visuals().weak_text_color(),
                                    );
                                }

                                if ui
                                    .add_enabled(
                                        refinement_blocker.is_none(),
                                        egui::Button::new("Subdivide and Scan"),
                                    )
                                    .on_hover_text(
                                        "Scan seven finer children using the saved inputs and backend.",
                                    )
                                    .on_disabled_hover_text(
                                        refinement_blocker.unwrap_or_default(),
                                    )
                                    .clicked()
                                {
                                    trigger_subdivide_scan = Some(res.clone());
                                    ui.close();
                                }
                            }
                        }

                        if let Some((lat, lon)) = normalized_coords {
                            let geo_pos = Position::new(lon, lat);
                            sections.begin(ui);
                            if ui
                                .add_enabled(node_access.edit_nodes, egui::Button::new("Add Node Here"))
                                .on_disabled_hover_text(super::windows::VIEW_ONLY_NETWORK)
                                .on_hover_text("Create a new network node at this map location.")
                                .clicked()
                            {
                                add_node_request = Some(geo_pos);
                                ui.close();
                            }
                            if ui
                                .add_enabled(
                                    node_access.edit_nodes,
                                    egui::Button::new("Add Marker Here"),
                                )
                                .on_disabled_hover_text(super::windows::VIEW_ONLY_NETWORK)
                                .on_hover_text("Place a visual marker and annotation at this location.")
                                .clicked()
                            {
                                add_marker_request = Some(geo_pos);
                                ui.close();
                            }

                            if ui.button("Viewshed from Here…")
                                .on_hover_text("Choose observer and target heights to see line of sight and a 360° horizon from this point.")
                                .clicked()
                            {
                                viewshed_request = Some(crate::engine::terrain::GeoPoint { lat, lon });
                                ui.close();
                            }

                            let context_menu_on_empty_space = !self.map_menu.site_pending
                                && self.map_menu.target_link.is_none()
                                && self.map_menu.target_result.is_none();
                            if context_menu_on_empty_space {
                                sections.begin(ui);
                                let label = if ruler_points.is_empty() {
                                    "Start Ruler Here"
                                } else {
                                    "Add Ruler Point Here"
                                };
                                if ui
                                    .button(label)
                                    .on_hover_text(
                                        "Start or extend a multi-point distance measurement.",
                                    )
                                    .clicked()
                                {
                                    if ruler_points.is_empty() {
                                        ruler_start_request = Some(geo_pos);
                                    } else {
                                        ruler_add_request = Some(geo_pos);
                                    }
                                    ui.close();
                                }
                                if ruler_points.len() >= 2
                                    && ui
                                        .button("Show Ruler Profile")
                                        .on_hover_text(
                                            "Open the terrain elevation profile along the measured path.",
                                        )
                                        .clicked()
                                {
                                    self.ruler.profile_visible = true;
                                    ui.close();
                                }
                                if !ruler_points.is_empty()
                                    && ui
                                        .button("Clear Ruler")
                                        .on_hover_text(
                                            "Remove all ruler points and the terrain profile.",
                                        )
                                        .clicked()
                                {
                                    ruler_clear_request = true;
                                    ui.close();
                                }
                                if self.amateur.highlighted_county.is_some()
                                    && ui
                                        .button("Clear County Outline")
                                        .on_hover_text(
                                            "Remove the highlighted county boundary from the map.",
                                        )
                                        .clicked()
                                {
                                    clear_highlighted_county = true;
                                    ui.close();
                                }
                            }
                        }

                        if advanced
                            && (self.neighbor_filter.is_some()
                                || selected_pair.is_some()
                                || self.graph_display.independent_paths.pinned().is_some())
                        {
                            sections.begin(ui);
                            if self.neighbor_filter.is_some()
                                && ui
                                    .button("Show All Nodes")
                                    .on_hover_text("Clear the temporary neighbor filter and restore every visible node.")
                                    .clicked()
                            {
                                clear_neighbor_filter_request = true;
                                ui.close();
                            }
                            if let Some((a, b)) = selected_pair {
                                if let Some(req) =
                                    crate::app::ui::windows::node_context_menu_independent_paths_item(
                                        ui,
                                        &[a, b],
                                    )
                                {
                                    node_menu_request = Some(req);
                                }
                                if ui
                                    .add_enabled(
                                        route_graph_blocker.is_none(),
                                        egui::Button::new("Find Best 5 Routes"),
                                    )
                                    .on_hover_text(
                                        "Open route search for the two selected nodes and choose fewer links or higher reliability.",
                                    )
                                    .on_disabled_hover_text(route_graph_blocker.unwrap_or_default())
                                    .clicked()
                                {
                                    best_paths_request = true;
                                    ui.close();
                                }
                                if ui
                                    .button("Propose Repeater Chain")
                                    .on_hover_text("Search a bounded corridor for allowed repeater sites with modeled radio hops, then preview before adding nodes.")
                                    .clicked()
                                {
                                    repeater_path_request = true;
                                    ui.close();
                                }
                            }
                            if self.graph_display.independent_paths.pinned().is_some()
                                && ui
                                    .button("Clear Independent Paths")
                                    .on_hover_text("Stop drawing the pinned independent paths.")
                                    .clicked()
                            {
                                self.graph_display.independent_paths.unpin();
                                ui.close();
                            }
                        }

                        if let Some(point) = point {
                            let (lat, lon) = (point.y(), super::normalize_lon(point.x()));
                            sections.begin(ui);
                            if advanced {
                                match packet_menu::show(ui, false, &mut packet_menu_hover) {
                                    Some(packet_menu::Action::Origin) => {
                                        packet_pick_origin_request = Some((lat, lon));
                                    }
                                    Some(packet_menu::Action::Target) => {
                                        packet_pick_target_request = Some((lat, lon));
                                    }
                                    Some(packet_menu::Action::CircleCenter) => {
                                        packet_center_circle_request = Some((lat, lon));
                                    }
                                    None => {}
                                }
                            }
                            show_details_at_point_submenu(
                                ui,
                                lat,
                                lon,
                                &mut point_details_env,
                            );
                            super::copy_coordinates_menu_item(ui, point);
                            super::google_maps_menu_item(ui, point);
                        }
                    }
                }) && !menu.response.should_close()
                    && let Some(hover) = packet_menu_hover
                {
                    hover.show(menu.response.rect);
                }
                }

                // While the Site Finder window previews its resolution, draw one example hex at the
                // map center sized to the chosen resolution, so the user can judge cell size on the map.
                if site_finder_resolution_preview {
                    let center = response.rect.center();
                    let center_geo = projector.unproject(center.to_vec2());
                    let meters_per_pixel = 156543.03392
                        * center_geo.y().to_radians().cos().abs().max(0.01)
                        / 2.0_f64.powf(memory.zoom());
                    let radius_px = (site_finder_resolution_m / meters_per_pixel) as f32;
                    let x_radius_px = radius_px
                        * crate::engine::site_finder::hex_ground_x_scale(center_geo.y()) as f32;
                    let points = (0..6)
                        .map(|index| {
                            let angle = (30.0 + index as f32 * 60.0).to_radians();
                            center + egui::vec2(
                                x_radius_px * angle.cos(),
                                -radius_px * angle.sin(),
                            )
                        })
                        .collect();
                    ui.painter().add(egui::Shape::convex_polygon(
                        points,
                        egui::Color32::from_rgba_unmultiplied(30, 170, 255, 48),
                        egui::Stroke::new(2.0, egui::Color32::from_rgb(20, 120, 220)),
                    ));

                    let label_offset =
                        (radius_px + 8.0).clamp(18.0, response.rect.height() * 0.35);
                    let label_position = center + egui::vec2(0.0, label_offset);
                    let label = format!(
                        "Example evaluation hex · {}",
                        self.unit_system.height(site_finder_resolution_m)
                    );
                    ui.painter().text(
                        label_position + egui::vec2(1.0, 1.0),
                        egui::Align2::CENTER_TOP,
                        &label,
                        egui::FontId::proportional(12.0),
                        egui::Color32::from_black_alpha(220),
                    );
                    ui.painter().text(
                        label_position,
                        egui::Align2::CENTER_TOP,
                        label,
                        egui::FontId::proportional(12.0),
                        egui::Color32::WHITE,
                    );
                }

                let traffic_position = |id| {
                    let node = mesh.get_node(id).filter(|n| node_visible(n))?;
                    Some(projector.project(Position::new(node.lon, node.lat)).to_pos2())
                };
                if let Some((highlight, ids)) = &traffic {
                    highlight.paint(ui.painter(), |alias| {
                        traffic_position(*ids.get(alias.checked_sub(1)? as usize)?)
                    });
                }
                if let Some(live) = traffic_live {
                    live.paint(ui.painter(), traffic_position);
                }
                for &(id, sender) in &traffic_endpoints {
                    if let Some(pos) = traffic_position(id) {
                        paint_traffic_endpoint(ui.painter(), pos, sender);
                    }
                }
                for (rect, galley, background, text) in focused_names {
                    ui.painter().rect_filled(rect.expand(2.), 3., background);
                    ui.painter().galley(rect.left_top(), galley, text);
                }
                if packet_delivery_active || live_preview_circle.is_some() {
                    if let (Some(route), Some(origin)) = (&packet_route, packet_origin_coords)
                        && live_preview_circle.is_none()
                    {
                        paint_packet_route(
                            ui.painter(), projector, mesh, origin, route,
                            PacketRouteStyle {
                                settings: &self.link_display,
                                mode: effective_link_view_mode,
                                range: packet_link_range,
                                connectivity: connectivity_scores.as_deref(),
                            },
                        );
                    }
                    paint_packet_delivery_overlays(
                        ui.painter(),
                        projector,
                        mesh,
                        packet_origin_coords,
                        packet_target_coords.or_else(|| {
                            packet_route.as_ref().filter(|_| live_preview_circle.is_none()).map(|route| route.target)
                        }),
                        live_preview_circle.or(packet_circle_coords),
                        packet_network_result,
                    );
                }

                if !site_targets_display.is_empty() || highlighted_target_links.is_some() {
                    paint_site_finder_targets(
                        ui.painter(),
                        projector,
                        &site_targets_display,
                        highlighted_target_links.as_ref(),
                    );
                }

                // Published after the closure as `visible_bounds` (west, south, east, north);
                // downloads, ham loading and fit-to-view use it, so it lags the camera by a frame.
                let nw = projector.unproject(response.rect.min.to_vec2());
                let se = projector.unproject(response.rect.max.to_vec2());
                new_visible_bounds = Some((
                    nw.x().min(se.x()), // min_lon
                    se.y().min(nw.y()), // min_lat
                    se.x().max(nw.x()), // max_lon
                    nw.y().max(se.y()), // max_lat
                ));
                if keyboard_navigation && !keyboard_menu && !any_picker_active {
                    let (offset, zoom) = ui.input_mut(|input| {
                        let mut key = |key| input.consume_key(egui::Modifiers::NONE, key);
                        let horizontal = i32::from(key(egui::Key::ArrowRight)) - i32::from(key(egui::Key::ArrowLeft));
                        let vertical = i32::from(key(egui::Key::ArrowDown)) - i32::from(key(egui::Key::ArrowUp));
                        let zoom = i32::from(key(egui::Key::Plus) || key(egui::Key::Equals)) - i32::from(key(egui::Key::Minus));
                        (egui::vec2(horizontal as f32, vertical as f32) * 56.0, zoom)
                    });
                    if offset != egui::Vec2::ZERO || zoom != 0 {
                        if offset != egui::Vec2::ZERO {
                            keyboard_pan = Some(projector.unproject(response.rect.center().to_vec2() + offset));
                        }
                        keyboard_zoom = zoom;
                        ui.ctx().request_repaint();
                    }
                }
                if map_focused {
                    ui.painter().rect_stroke(
                        response.rect,
                        0.0,
                        egui::Stroke::new(1.5, ui.visuals().selection.stroke.color),
                        egui::StrokeKind::Inside,
                    );
                }
                amateur_map_zoom = memory.zoom();
            });

            // The base map's tiles are drawn by Walkers; warm its cache with the ring just
            // outside the view so a pan finds them decoded instead of loading them on screen.
            match map_manager.base_map {
                crate::map::tiles::BaseMap::None => {}
                crate::map::tiles::BaseMap::Road => map_manager.road_tiles.prefetch_margin(1),
                crate::map::tiles::BaseMap::Topographic => {
                    map_manager.topographic_tiles.prefetch_margin(1)
                }
                crate::map::tiles::BaseMap::Satellite => {
                    map_manager.satellite_tiles.prefetch_margin(1)
                }
            }
            if let Some(center) = keyboard_pan {
                map_manager.memory.center_at(center);
            }
            if keyboard_zoom != 0 {
                let _ = map_manager.memory.set_zoom(map_manager.memory.zoom() + f64::from(keyboard_zoom));
            }
            super::map_attribution::show(ui, viewport, basemap_credit, show_srtm, credit_route);

            if self.tile_manager.active
                && crate::app::ui::tile_manager::show_mode_header(ui, viewport)
            {
                let ctx = ui.ctx().clone();
                self.set_tile_manager_mode(false, &ctx);
            }
            if self.packet_delivery.map_interaction
                != crate::app::packet_delivery::PacketMapInteraction::None
                && show_packet_interaction_banner(
                    ui,
                    viewport,
                    self.packet_delivery.map_interaction,
                )
            {
                packet_cancel_interaction_request = true;
            } else if site_target_picker_active
                && show_site_target_picker_banner(ui, viewport, site_target_count)
            {
                site_target_cancel_picking = true;
            } else if let Some(state) = site_results_capsule {
                site_results_capsule_action =
                    super::site_results_capsule::show(ui, viewport, state);
            }

            self.visible_bounds = new_visible_bounds;
            self.amateur.current_bounds = self.visible_bounds.map(
                |(min_lon, min_lat, max_lon, max_lat)| crate::amateur::HamBounds {
                    west: min_lon,
                    south: min_lat,
                    east: max_lon,
                    north: max_lat,
                },
            );
            if show_amateur_overlay && let Some(bounds) = self.amateur.current_bounds {
                self.amateur.set_view(bounds, amateur_map_zoom);
                self.amateur.update_geocoding_view(bounds, ui.ctx());
            }
            if let Some((license, toggle)) = amateur_license_click.take() {
                if toggle {
                    if let std::collections::hash_map::Entry::Vacant(e) = self.amateur.selected.entry(license.uls_id) {
                        e.insert(license);
                    } else {
                        self.amateur.selected.remove(&license.uls_id);
                    }
                } else {
                    self.amateur.selected.clear();
                    self.amateur.selected.insert(license.uls_id, license);
                }
                self.amateur.candidate_links.clear();
            }
            if let Some((marker, zoom)) = amateur_marker_request.take() {
                if zoom < 15.0 && marker.address_count > 1 {
                    self.map_manager
                        .memory
                        .center_at(Position::new(marker.lon, marker.lat));
                    let _ = self.map_manager.memory.set_zoom((zoom + 2.0).min(18.0));
                } else {
                    self.amateur.open_group(marker);
                }
            }
            if let Some((polygon, append)) = amateur_lasso_request.take() {
                self.amateur
                    .select_in_polygon(polygon, append, ui.ctx().clone());
            }
            if clear_amateur_selection {
                self.amateur.selected.clear();
                self.amateur.candidate_links.clear();
            }
            if clear_highlighted_county {
                self.amateur.highlighted_county = None;
            }
            if clear_highlighted_find_point && self.amateur.highlighted_find_point.take().is_some() {
                ui.ctx().request_repaint();
            }

            if let Some(res) = trigger_subdivide_scan {
                self.start_site_refinement(ui.ctx(), res);
            }
            if refresh_selected_site && self.site_scan.suppression_work.is_busy() {
                self.request_site_suppression(self.site_settings.cluster_radius, self.site_settings.jealousy, ui.ctx());
            }

            // The map closure only records what the user asked for (`*_request` locals); those
            // are applied below, after the closure's field borrows of `self` have ended.
            // A finished drag becomes one undoable move if the node actually moved (> ~1 m).
            if let Some((id, start_lat, start_lon)) = recalc_after_drag
                && let Some(n) = self.mesh.get_node(id) {
                    let end_lat = n.lat;
                    let end_lon = n.lon;
                    if (start_lat - end_lat).abs() > 0.00001
                        || (start_lon - end_lon).abs() > 0.00001
                        || (self.is_online_network() && (start_lat != end_lat || start_lon != end_lon))
                    {
                        self.commit_online_node_drag(id, end_lat, end_lon);
                        self.push_command(NetworkCommand::NodeMoved {
                            id,
                            before_lat: start_lat,
                            before_lon: start_lon,
                            after_lat: end_lat,
                            after_lon: end_lon,
                        });
                        self.save_network();
                        self.trigger_recalculation(ui.ctx(), Some(id));
                        self.trigger_coverage_for_selection(ui.ctx(), false);
                    }
                }

            // A node dragged out of the cell its visible coverage was computed on starts a new
            // viewport-bounded GPU preview. Starting it cancels the one still running, so the
            // preview follows the node without queueing work.
            if trigger_coverage_preview
                && let Some(dragging_id) = self.dragging_node.map(|drag| drag.id)
                && let Some(at) = self.mesh.get_node(dragging_id).map(|node| (node.lat, node.lon))
            {
                self.trigger_coverage_for_selection(ui.ctx(), true);
                let version = self.coverage_run.active_coverage_version;
                if let Some(drag) = self.dragging_node.as_mut() {
                    drag.preview.requested(version, at);
                }
            }

            if let Some(observer) = viewshed_request {
                self.viewshed.open_at(observer);
            }
            if let Some(geo_pos) = add_node_request {
                self.place_map_node(ui.ctx(), geo_pos);
            }

            if let Some(geo_pos) = add_marker_request
                && let Some(new_id) = self.allocate_node_id_for_edit() {
                let new_node = crate::graph::models::NodeProfile {
                    id: new_id,
                    name: format!("Marker {}", self.mesh.node_count() + 1),
                    lat: geo_pos.y(),
                    lon: geo_pos.x(),
                    node_type: crate::graph::models::NodeType::Marker,
                    marker_icon: Some(crate::graph::models::MarkerIcon::Pin),
                    ..crate::graph::models::NodeProfile::default()
                };
                self.mesh.add_node(new_node.clone());
                self.push_command(crate::app::NetworkCommand::NodeAdded(new_node));
                self.save_network();
            }



            if let Some(action) = map_node_action {
                self.apply_map_node_action(ui.ctx(), action);
            }
        });

                if let Some((src_id, dst_id)) = evaluate_link_request {
                    crate::app::actions::select_link_profile(
                        &mut self.link_inspection.evaluate_link,
                        src_id,
                        dst_id,
                    );
                }

                if ruler_clear_request {
                    self.ruler.points.clear();
                    self.ruler.anchor_press = None;
                    self.ruler.profile_visible = false;
                    self.refresh_ruler_profile(ui.ctx());
                } else if let Some(geo_pos) = ruler_start_request {
                    self.ruler.points = vec![(geo_pos.y(), geo_pos.x())];
                    self.ruler.profile_visible = false;
                    self.refresh_ruler_profile(ui.ctx());
                } else if let Some(geo_pos) = ruler_add_request {
                    self.ruler.points.push((geo_pos.y(), geo_pos.x()));
                    self.ruler.profile_visible = self.ruler.points.len() >= 2;
                    self.refresh_ruler_profile(ui.ctx());
                } else if ruler_profile_refresh {
                    self.ruler.profile_visible = self.ruler.points.len() >= 2;
                    self.refresh_ruler_profile(ui.ctx());
                }

                if trigger_preview
                    && let Some((source_id, target_id)) = preview_link_pair(
                        &self.mesh,
                        &self.selection.selected_nodes,
                        self.dragging_node.is_some(),
                    )
                    && let Some(endpoints) = self
                        .mesh
                        .get_node(source_id)
                        .zip(self.mesh.get_node(target_id))
                        .map(|(source, target)| {
                            [(source.lat, source.lon), (target.lat, target.lon)]
                        })
                {
                    self.request_link_path(
                        crate::app::LinkPathKind::Preview,
                        source_id,
                        target_id,
                        endpoints,
                    );
                }

                if let Some((source_id, target_id)) = self.link_inspection.selected_link
                    && self.link_inspection.selected_link_eval.is_none()
                {
                    let endpoints = self
                        .mesh
                        .get_node(source_id)
                        .zip(self.mesh.get_node(target_id))
                        .map(|(source, target)| {
                            [(source.lat, source.lon), (target.lat, target.lon)]
                        });
                    if let Some(endpoints) = endpoints {
                        self.request_link_path(
                            crate::app::LinkPathKind::SelectedOverlay,
                            source_id,
                            target_id,
                            endpoints,
                        );
                    }
                }

                if let Some(request) = node_menu_request {
                    self.handle_node_menu_request(ui.ctx(), request);
                }
                if clear_neighbor_filter_request {
                    self.neighbor_filter = None;
                }
                if best_paths_request {
                    self.open_best_paths_dialog();
                }
                if repeater_path_request {
                    self.open_repeater_path();
                }
                if let Some(action) = site_results_capsule_action {
                    use super::site_results_capsule::CapsuleAction;
                    let ctx = ui.ctx().clone();
                    match action {
                        CapsuleAction::OpenWindow => self.site_scan.show_site_finder_window = true,
                        CapsuleAction::ExportJson => {
                            self.site_scan.start_site_finder_json_export(&ctx)
                        }
                        CapsuleAction::ExportImage => self.start_site_finder_image_export(&ctx),
                        CapsuleAction::Clear => self.clear_site_finder_results(),
                        CapsuleAction::CancelExport => self.site_scan.export_control.cancel(),
                    }
                }
                if let Some(point) = point_data_check_request {
                    self.downloads.point_data_check.inspect(point);
                    self.downloads.show_downloads_dialog = true;
                }
                if packet_cancel_interaction_request {
                    self.packet_delivery.map_interaction =
                        crate::app::packet_delivery::PacketMapInteraction::None;
                } else if let Some((sender, id)) = traffic_pick_request {
                    self.packet_delivery
                        .pick_traffic_node(sender, id, &self.mesh);
                }
                if let Some((lat, lon)) = packet_pick_origin_request {
                    self.open_packet_delivery_window();
                    self.packet_delivery.set_origin_point(lat, lon);
                    self.packet_delivery.map_interaction =
                        crate::app::packet_delivery::PacketMapInteraction::None;
                }
                if let Some((lat, lon)) = packet_pick_target_request {
                    self.open_packet_delivery_window();
                    self.packet_delivery.scope =
                        crate::app::packet_delivery::PacketDeliveryScope::SingleTargetPoint;
                    self.packet_delivery.set_target_point(lat, lon);
                    self.packet_delivery.map_interaction =
                        crate::app::packet_delivery::PacketMapInteraction::None;
                }
                if !packet_cancel_interaction_request
                    && let Some(next_interaction) = packet_draw_circle_state_request
                {
                    self.packet_delivery.map_interaction = next_interaction;
                }
                if !packet_cancel_interaction_request
                    && let Some((lat, lon, radius_m)) = packet_draw_circle_finish_request
                {
                    self.packet_delivery.scope =
                        crate::app::packet_delivery::PacketDeliveryScope::TargetCircle;
                    self.packet_delivery.set_circle(lat, lon, radius_m);
                    self.packet_delivery.map_interaction =
                        crate::app::packet_delivery::PacketMapInteraction::None;
                }
                if let Some((lat, lon)) = packet_center_circle_request {
                    self.open_packet_delivery_window();
                    self.packet_delivery.scope =
                        crate::app::packet_delivery::PacketDeliveryScope::TargetCircle;
                    self.packet_delivery.set_circle_center(lat, lon);
                    self.packet_delivery.map_interaction =
                        crate::app::packet_delivery::PacketMapInteraction::None;
                }
                if site_target_cancel_picking {
                    self.site_scan.site_workbench.picking_targets = false;
                }
                if let Some(node_id) = site_target_toggle_node {
                    self.site_scan.site_workbench.toggle_node_target(node_id);
                }
                if let Some((lat, lon)) = site_target_pick_point {
                    self.site_scan.site_workbench.add_map_point(lat, lon);
                }
            },
        );
    }
}

fn paint_pill_label(painter: &egui::Painter, center: egui::Pos2, text: &str, color: egui::Color32) {
    let galley = painter.layout_no_wrap(text.to_string(), egui::FontId::proportional(11.0), color);
    let rect = egui::Rect::from_center_size(center, galley.size() + egui::vec2(8.0, 4.0));
    painter.rect_filled(rect, 4.0, egui::Color32::from_black_alpha(190));
    painter.galley(rect.left_top() + egui::vec2(4.0, 2.0), galley, color);
}

#[cfg(test)]
mod tests;
