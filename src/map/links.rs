//! Directional link geometry shared by the flat and perspective maps.
use crate::app::ui::clip_line_to_rect;

/// Screen-space geometry of a drawn directional link: the offset arrow shaft and its whisker tick.
/// Shared by drawing and hit-testing so clicks/hovers line up with what's actually on screen.
pub(crate) struct DirectionalLinkGeometry {
    pub(crate) start: egui::Pos2,
    pub(crate) end: egui::Pos2,
    pub(crate) whisker_start: egui::Pos2,
    pub(crate) whisker_end: egui::Pos2,
    /// Second barb, present only when the whisker has been pulled off the shaft (see
    /// `whisker_edge_px`). Alongside `whisker_start`->`whisker_end` it turns the lone tick into a
    /// self-contained single-barbed arrow, since floating free of the shaft it would otherwise
    /// read as a stray diagonal mark rather than a direction indicator.
    pub(crate) whisker_barb_end: Option<egui::Pos2>,
}

/// Computes the on-screen geometry for a directional arrow representing a network link between
/// two nodes. An offset is applied so that bidirectional links (A->B and B->A) do not overlap
/// each other on the map.
///
/// `whisker_edge_px`, when set, pulls the direction whisker out to that perpendicular distance
/// from the link's centerline (on the same side as the arrow's own offset) instead of leaving it
/// on the line itself. This is used while the link's evaluation overlay is displayed so the
/// whisker sits at the overlay's outer edge rather than being hidden underneath it.
///
/// `p1`/`p2` are node centers in screen px and `r1`/`r2` their marker radii; the shaft starts and
/// ends just outside the markers. `None` when the nodes are under 10 px apart or the markers
/// leave no room for a shaft.
pub(crate) fn directional_link_geometry(
    p1: egui::Pos2,
    p2: egui::Pos2,
    r1: f32,
    r2: f32,
    clip_rect: egui::Rect,
    whisker_edge_px: Option<f32>,
) -> Option<DirectionalLinkGeometry> {
    let vec = p2 - p1;
    let length = vec.length();
    if length < 10.0 {
        return None;
    }

    let dir = vec / length;
    let perp = egui::vec2(-dir.y, dir.x);
    let offset = perp * 3.0; // Offset by 3 pixels so A->B and B->A don't overlap

    // Reduce the usual 4-point margins as the markers approach one another.
    // A zero radius denotes a frustum cut, with no marker or margin.
    let border = |radius: f32| (radius * radius - 9.0).max(0.0).sqrt();
    let gap = length - border(r1) - border(r2);
    if gap <= 0.0 {
        return None;
    }
    let margin = (gap * 0.2).min(4.0);
    let clearance = |radius: f32| {
        if radius > 0.0 {
            border(radius) + margin
        } else {
            0.0
        }
    };
    let t_start = clearance(r1);
    let t_end = length - clearance(r2);

    let start = p1 + offset + dir * t_start;
    let end = p1 + offset + dir * t_end;

    let rot = egui::emath::Rot2::from_angle(std::f32::consts::TAU / 12.0);
    let tip_length = 12.0_f32.min(length / 3.0).min((t_end - t_start) * 0.5);

    // Center the whisker on the visible part of the shaft, so it stays on screen when an end
    // is clipped by the viewport.
    let mid = if let Some((s1, s2)) = clip_line_to_rect(start, end, clip_rect) {
        s1 + (s2 - s1) * 0.5
    } else {
        start + (end - start) * 0.5
    };

    let (whisker_start, whisker_end, whisker_barb_end) = if let Some(edge_px) = whisker_edge_px {
        // Recover the point on the (unoffset) centerline and re-project it out to the overlay's edge.
        let anchor = (mid - offset) + perp * edge_px;
        // Build a small self-contained arrow (shaft + single barb) since, floating free of the
        // link's shaft, a lone angled tick no longer reads as a direction indicator on its own.
        let half_shaft = tip_length * 0.5;
        let tip = anchor + dir * half_shaft;
        let tail = anchor - dir * half_shaft;
        let barb_end = tip - (rot.inverse() * dir) * tip_length;
        (tail, tip, Some(barb_end))
    } else {
        (mid, mid - (rot.inverse() * dir) * tip_length, None)
    };

    Some(DirectionalLinkGeometry {
        start,
        end,
        whisker_start,
        whisker_end,
        whisker_barb_end,
    })
}
