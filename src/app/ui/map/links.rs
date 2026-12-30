use super::*;

/// Perpendicular distance (screen px) the selected-link evaluation overlay is shifted from the
/// link's centerline, toward the side of the arrow whose direction was selected.
pub(super) const LINK_OVERLAY_OFFSET_PX: f32 = 8.0;
/// Stroke width of the selected-link evaluation overlay.
pub(super) const LINK_OVERLAY_STROKE_WIDTH: f32 = 6.0;
/// Extra clearance kept between the overlay's outer edge and the relocated whisker.
pub(super) const LINK_OVERLAY_WHISKER_MARGIN: f32 = 2.0;
/// Base stroke width (screen px) of a network link's arrow, before selection emphasis.
pub(super) const LINK_BASE_STROKE_WIDTH: f32 = 2.0;
/// How much wider a link is drawn when it touches a selected node.
pub(super) const LINK_SELECTED_WIDTH_SCALE: f32 = 1.75;
/// How much of their opacity links keep when a selection exists but excludes them.
pub(super) const LINK_UNRELATED_ALPHA_SCALE: f32 = 0.6;
pub(crate) use crate::map::links::{DirectionalLinkGeometry, directional_link_geometry};
/// Paints previously-computed directional link geometry (arrow shaft + whisker) with the given stroke.
pub(super) fn paint_directional_link_geometry(
    painter: &egui::Painter,
    geom: &DirectionalLinkGeometry,
    stroke: egui::Stroke,
) {
    painter.line_segment([geom.start, geom.end], stroke);
    painter.line_segment([geom.whisker_start, geom.whisker_end], stroke);
    if let Some(barb_end) = geom.whisker_barb_end {
        painter.line_segment([geom.whisker_end, barb_end], stroke);
    }
}

/// How a network link is drawn relative to its unselected baseline, given the node selection.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LinkSelectionEmphasis {
    /// Multiplier on the link's stroke width. Constant across zoom, like the base width.
    pub(super) width_scale: f32,
    /// Multiplier applied to the link color's existing alpha, so links that are already
    /// translucent only ever get dimmer, never brighter.
    pub(super) alpha_scale: f32,
}

impl LinkSelectionEmphasis {
    pub(super) const NEUTRAL: Self = Self {
        width_scale: 1.0,
        alpha_scale: 1.0,
    };
}

/// Decides a link's emphasis from the current node selection. A link touching *any* selected node
/// is drawn bold in its normal view-mode color; every other link fades. With nothing selected all
/// links render exactly as they did before any selection existed.
pub(super) fn link_selection_emphasis(
    selected_nodes: &std::collections::HashSet<crate::graph::models::NodeId>,
    source_id: crate::graph::models::NodeId,
    target_id: crate::graph::models::NodeId,
) -> LinkSelectionEmphasis {
    if selected_nodes.is_empty() {
        LinkSelectionEmphasis::NEUTRAL
    } else if selected_nodes.contains(&source_id) || selected_nodes.contains(&target_id) {
        LinkSelectionEmphasis {
            width_scale: LINK_SELECTED_WIDTH_SCALE,
            alpha_scale: 1.0,
        }
    } else {
        LinkSelectionEmphasis {
            width_scale: 1.0,
            alpha_scale: LINK_UNRELATED_ALPHA_SCALE,
        }
    }
}

/// Scales a color's opacity multiplicatively. `egui::Color32` is premultiplied, so this dims the
/// color toward fully transparent rather than overriding whatever alpha it already had.
pub(super) fn fade_color(color: egui::Color32, alpha_scale: f32) -> egui::Color32 {
    if alpha_scale >= 1.0 {
        color
    } else {
        color.linear_multiply(alpha_scale.max(0.0))
    }
}

pub(in crate::app::ui) enum DirectionHighlight {
    None,
    EvaluationOverlay,
    Bold,
}

pub(in crate::app::ui) fn link_strokes(
    selected: &std::collections::HashSet<NodeId>,
    pair: (NodeId, NodeId),
    color: egui::Color32,
    highlight: DirectionHighlight,
) -> [egui::Stroke; 2] {
    let emphasis = link_selection_emphasis(selected, pair.0, pair.1);
    let (scale, alpha) = match highlight {
        DirectionHighlight::None => (emphasis.width_scale, emphasis.alpha_scale),
        DirectionHighlight::EvaluationOverlay => (emphasis.width_scale, 1.0),
        DirectionHighlight::Bold => (LINK_SELECTED_WIDTH_SCALE, 1.0),
    };
    let width = LINK_BASE_STROKE_WIDTH * scale;
    [
        egui::Stroke::new(
            width + 2.0,
            fade_color(egui::Color32::from_black_alpha(150), alpha),
        ),
        egui::Stroke::new(width, fade_color(color, alpha)),
    ]
}

/// The pair a provisional link should span, if the current selection calls for
/// one.
///
/// Exactly two selectable nodes with no computed link between them would
/// otherwise show nothing at all, leaving no way to see how far the pair is
/// from connecting. A pair the link calculation already accepted has a real
/// link and never gets a provisional one. The result is ordered by id so the
/// same two nodes always yield the same direction, and is `None` the instant
/// the selection is anything other than exactly these two — which is what makes
/// the provisional link disappear.
///
/// Dragging suppresses it: the samples cost a full propagation sweep and the endpoints
/// move every frame.
pub(super) fn preview_link_pair(
    mesh: &crate::graph::routing::MeshNetwork,
    selected_nodes: &std::collections::HashSet<crate::graph::models::NodeId>,
    dragging: bool,
) -> Option<(crate::graph::models::NodeId, crate::graph::models::NodeId)> {
    if selected_nodes.len() != 2 || dragging {
        return None;
    }

    let mut ids: Vec<&crate::graph::models::NodeId> = selected_nodes.iter().collect();
    ids.sort();
    let (source_id, target_id) = (*ids[0], *ids[1]);

    let linkable = [&source_id, &target_id].iter().all(|id| {
        mesh.get_node(**id).is_some_and(|node| {
            node.enabled && !node.hidden && node.node_type != crate::graph::models::NodeType::Marker
        })
    });
    let already_linked = mesh.links().any(|link| {
        (link.source_id == source_id && link.target_id == target_id)
            || (link.source_id == target_id && link.target_id == source_id)
    });

    (linkable && !already_linked).then_some((source_id, target_id))
}

/// Screen-space length of one lit run of the provisional link's dashes.
pub(super) const PREVIEW_LINK_DASH_PX: f32 = 9.0;
/// Screen-space gap between those dashes.
pub(super) const PREVIEW_LINK_GAP_PX: f32 = 6.0;
/// Stroke width of the provisional link. Wider than a real link so it reads as
/// a deliberate annotation, but dashed so it can never be mistaken for one.
pub(super) const PREVIEW_LINK_STROKE_WIDTH: f32 = 3.0;

/// Paints a polyline as dashes while letting every segment keep its own color.
///
/// `egui::Shape::dashed_line` applies a single stroke to the whole line, which
/// would throw away the per-sample fade margin coloring, so the dash phase is
/// walked here instead: each segment is clipped to whatever part of it falls
/// inside a lit run.
pub(super) fn paint_dashed_polyline(
    painter: &egui::Painter,
    points: &[(egui::Pos2, egui::Color32)],
    width: f32,
) {
    let period = PREVIEW_LINK_DASH_PX + PREVIEW_LINK_GAP_PX;
    // Floor on every advance so a degenerate span cannot stall the walk.
    let min_step = 0.01_f32;
    let mut travelled = 0.0_f32;

    for window in points.windows(2) {
        let (start, color) = window[0];
        let end = window[1].0;
        let length = (end - start).length();
        if length <= min_step {
            continue;
        }
        let direction = (end - start) / length;

        let mut cursor = 0.0_f32;
        while cursor < length {
            let phase = (travelled + cursor).rem_euclid(period);
            if phase < PREVIEW_LINK_DASH_PX {
                let lit = (PREVIEW_LINK_DASH_PX - phase).min(length - cursor);
                painter.line_segment(
                    [
                        start + direction * cursor,
                        start + direction * (cursor + lit),
                    ],
                    egui::Stroke::new(width, color),
                );
                cursor += lit.max(min_step);
            } else {
                cursor += (period - phase).max(min_step);
            }
        }
        travelled += length;
    }
}

/// Shortest distance from a point to a line segment.
pub(super) fn distance_point_to_segment(point: egui::Pos2, a: egui::Pos2, b: egui::Pos2) -> f32 {
    let v = b - a;
    let w = point - a;
    let c1 = w.dot(v);
    let c2 = v.dot(v);
    if c1 <= 0.0 {
        w.length()
    } else if c2 <= c1 {
        (point - b).length()
    } else {
        let proj = a + v * (c1 / c2);
        (point - proj).length()
    }
}
