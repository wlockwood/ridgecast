//! Screen-space geometry for knocking finer Site Finder hexes out of coarser ones.
//!
//! Recursive scans draw each resolution tier as translucent hexes. Painting a fine tier over its
//! coarse parent blends the two colors, so each coarse hex is instead drawn *minus* the finer
//! hexes that cover it. Hexes are convex, which keeps the difference simple: subtracting a convex
//! cutter from a convex piece yields convex pieces that fan-triangulate directly.

use egui::Pos2;

/// Pieces smaller than this (px²) are numerical slivers along shared edges and are dropped.
const MIN_PIECE_AREA_PX2: f32 = 0.02;
/// Distance (px) within which a point counts as on a cutter's boundary rather than outside it.
const EDGE_EPSILON_PX: f32 = 1e-3;
/// Segments shorter than this (px) are left out of knocked-out outlines.
const MIN_SEGMENT_LENGTH_PX: f32 = 0.05;
/// Safety cap on pieces per hex so a pathological cluster cannot blow up the mesh. Past it the
/// remaining cutters are ignored and the hex paints with a little overlap.
const MAX_PIECES_PER_HEX: usize = 128;

/// One convex hexagon's screen corners, in drawing order.
pub(super) type HexCorners = [Pos2; 6];

fn signed_area(polygon: &[Pos2]) -> f32 {
    let mut twice = 0.0;
    for (index, a) in polygon.iter().enumerate() {
        let b = polygon[(index + 1) % polygon.len()];
        twice += a.x * b.y - b.x * a.y;
    }
    twice * 0.5
}

/// Positive when `p` lies to the left of the directed line `a -> b` (shoelace convention).
fn cross(a: Pos2, b: Pos2, p: Pos2) -> f32 {
    (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x)
}

fn bounds(points: &[Pos2]) -> egui::Rect {
    egui::Rect::from_points(points)
}

/// +1 or -1 so that `cross(..) * sign` is positive inside a polygon of either winding.
fn inside_sign(polygon: &[Pos2]) -> f32 {
    if signed_area(polygon) < 0.0 {
        -1.0
    } else {
        1.0
    }
}

/// Sutherland-Hodgman clip of `polygon` against one half-plane of the line `a -> b`.
/// `sign` flips which side counts as inside; a vertex on the line is kept.
fn clip_half_plane(polygon: &[Pos2], a: Pos2, b: Pos2, sign: f32) -> Vec<Pos2> {
    let mut clipped = Vec::with_capacity(polygon.len() + 2);
    for (index, &current) in polygon.iter().enumerate() {
        let next = polygon[(index + 1) % polygon.len()];
        let side_current = cross(a, b, current) * sign;
        let side_next = cross(a, b, next) * sign;
        let current_inside = side_current >= 0.0;
        if current_inside {
            clipped.push(current);
        }
        if current_inside != (side_next >= 0.0) {
            let t = side_current / (side_current - side_next);
            clipped.push(current + (next - current) * t);
        }
    }
    clipped
}

/// Appends the convex pieces of `piece` minus convex `cutter` to `out`.
fn subtract_convex(piece: Vec<Pos2>, cutter: &[Pos2], out: &mut Vec<Vec<Pos2>>) {
    if !bounds(&piece).intersects(bounds(cutter)) {
        out.push(piece);
        return;
    }
    let sign = inside_sign(cutter);
    let mut rest = piece;
    for index in 0..cutter.len() {
        let a = cutter[index];
        let b = cutter[(index + 1) % cutter.len()];
        // The part beyond this edge is outside the cutter whatever the later edges say; what is
        // left over is tested against the next edge.
        let outside = clip_half_plane(&rest, a, b, -sign);
        if outside.len() >= 3 && signed_area(&outside).abs() >= MIN_PIECE_AREA_PX2 {
            out.push(outside);
        }
        rest = clip_half_plane(&rest, a, b, sign);
        if rest.len() < 3 {
            return;
        }
    }
}

/// The convex pieces of `hex` left after removing every hex in `cutters`.
///
/// Empty when the cutters cover the hex completely. With no overlapping cutter the result is the
/// hex itself as a single piece.
pub(super) fn knock_out_fill(hex: &HexCorners, cutters: &[HexCorners]) -> Vec<Vec<Pos2>> {
    let mut pieces = vec![hex.to_vec()];
    for cutter in cutters {
        if pieces.len() > MAX_PIECES_PER_HEX {
            break;
        }
        let mut next = Vec::with_capacity(pieces.len() + 6);
        for piece in pieces {
            subtract_convex(piece, cutter, &mut next);
        }
        pieces = next;
        if pieces.is_empty() {
            break;
        }
    }
    pieces
}

/// Parameter interval `(t_enter, t_exit)` of segment `a -> b` that lies inside convex `cutter`.
fn inside_interval(a: Pos2, b: Pos2, cutter: &[Pos2]) -> Option<(f32, f32)> {
    let sign = inside_sign(cutter);
    let (mut t_enter, mut t_exit) = (0.0f32, 1.0f32);
    for index in 0..cutter.len() {
        let edge_a = cutter[index];
        let edge_b = cutter[(index + 1) % cutter.len()];
        let length = (edge_b - edge_a).length();
        if length <= f32::EPSILON {
            continue;
        }
        // Signed distance in px, positive toward the cutter's interior.
        let side_a = cross(edge_a, edge_b, a) * sign / length;
        let side_b = cross(edge_a, edge_b, b) * sign / length;
        let a_inside = side_a >= -EDGE_EPSILON_PX;
        let b_inside = side_b >= -EDGE_EPSILON_PX;
        match (a_inside, b_inside) {
            (true, true) => {}
            (false, false) => return None,
            _ => {
                let t = (-EDGE_EPSILON_PX - side_a) / (side_b - side_a);
                if a_inside {
                    t_exit = t_exit.min(t);
                } else {
                    t_enter = t_enter.max(t);
                }
            }
        }
    }
    (t_enter < t_exit).then_some((t_enter, t_exit))
}

/// The parts of segment `a -> b` that lie outside every hex in `cutters`.
pub(super) fn knock_out_segment(a: Pos2, b: Pos2, cutters: &[HexCorners]) -> Vec<(Pos2, Pos2)> {
    let mut visible = vec![(0.0f32, 1.0f32)];
    for cutter in cutters {
        let Some((cut_start, cut_end)) = inside_interval(a, b, cutter) else {
            continue;
        };
        let mut next = Vec::with_capacity(visible.len() + 1);
        for (start, end) in visible {
            if cut_end <= start || cut_start >= end {
                next.push((start, end));
                continue;
            }
            if cut_start > start {
                next.push((start, cut_start));
            }
            if cut_end < end {
                next.push((cut_end, end));
            }
        }
        visible = next;
        if visible.is_empty() {
            break;
        }
    }
    visible
        .into_iter()
        .map(|(start, end)| (a + (b - a) * start, a + (b - a) * end))
        .filter(|(start, end)| (*end - *start).length() >= MIN_SEGMENT_LENGTH_PX)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(center: Pos2, radius: f32) -> HexCorners {
        std::array::from_fn(|index| {
            let angle = (30.0 + index as f32 * 60.0).to_radians();
            egui::pos2(
                center.x + radius * angle.cos(),
                center.y - radius * angle.sin(),
            )
        })
    }

    fn total_area(pieces: &[Vec<Pos2>]) -> f32 {
        pieces.iter().map(|piece| signed_area(piece).abs()).sum()
    }

    fn hex_area(radius: f32) -> f32 {
        1.5 * 3.0f32.sqrt() * radius * radius
    }

    #[test]
    fn no_cutters_leaves_the_hex_whole() {
        let parent = hex(egui::pos2(100.0, 100.0), 40.0);
        let pieces = knock_out_fill(&parent, &[]);
        assert_eq!(pieces.len(), 1);
        assert!((total_area(&pieces) - hex_area(40.0)).abs() < 0.5);
    }

    #[test]
    fn distant_cutter_changes_nothing() {
        let parent = hex(egui::pos2(100.0, 100.0), 40.0);
        let far = hex(egui::pos2(900.0, 900.0), 20.0);
        let pieces = knock_out_fill(&parent, &[far]);
        assert!((total_area(&pieces) - hex_area(40.0)).abs() < 0.5);
    }

    #[test]
    fn centered_child_removes_exactly_its_area() {
        let center = egui::pos2(100.0, 100.0);
        let parent = hex(center, 40.0);
        let child = hex(center, 20.0);
        let pieces = knock_out_fill(&parent, &[child]);
        let expected = hex_area(40.0) - hex_area(20.0);
        assert!((total_area(&pieces) - expected).abs() < 1.0);
    }

    #[test]
    fn cutter_covering_the_hex_leaves_nothing() {
        let center = egui::pos2(100.0, 100.0);
        let parent = hex(center, 20.0);
        let big = hex(center, 40.0);
        assert!(knock_out_fill(&parent, &[big]).is_empty());
    }

    #[test]
    fn protruding_cutter_removes_only_the_shared_area() {
        let parent = hex(egui::pos2(100.0, 100.0), 40.0);
        // A child centered on the parent's right edge, half outside it.
        let inradius = 40.0 * 3.0f32.sqrt() / 2.0;
        let child = hex(egui::pos2(100.0 + inradius, 100.0), 20.0);
        let pieces = knock_out_fill(&parent, &[child]);
        let removed = hex_area(40.0) - total_area(&pieces);
        // Half of the child lies inside the parent.
        assert!(
            (removed - hex_area(20.0) / 2.0).abs() < 1.5,
            "removed {removed}, expected about {}",
            hex_area(20.0) / 2.0
        );
    }

    #[test]
    fn seven_child_cluster_covers_the_parent() {
        // Nested cluster at half radius: one child on the parent's center and six on its edge
        // midpoints, which is how Site Finder subdivides a hex.
        let center = egui::pos2(200.0, 200.0);
        let parent = hex(center, 60.0);
        let inradius = 60.0 * 3.0f32.sqrt() / 2.0;
        let mut children = vec![hex(center, 30.0)];
        for index in 0..6 {
            let angle = (index as f32 * 60.0).to_radians();
            children.push(hex(
                egui::pos2(
                    center.x + inradius * angle.cos(),
                    center.y - inradius * angle.sin(),
                ),
                30.0,
            ));
        }
        let pieces = knock_out_fill(&parent, &children);
        assert!(
            total_area(&pieces) < 1.0,
            "uncovered area {}",
            total_area(&pieces)
        );
    }

    #[test]
    fn winding_of_the_cutter_does_not_matter() {
        let center = egui::pos2(100.0, 100.0);
        let parent = hex(center, 40.0);
        let mut child = hex(center, 20.0);
        child.reverse();
        let pieces = knock_out_fill(&parent, &[child]);
        let expected = hex_area(40.0) - hex_area(20.0);
        assert!((total_area(&pieces) - expected).abs() < 1.0);
    }

    #[test]
    fn segment_through_a_cutter_is_split_around_it() {
        let cutter = hex(egui::pos2(50.0, 0.0), 10.0);
        let pieces = knock_out_segment(egui::pos2(0.0, 0.0), egui::pos2(100.0, 0.0), &[cutter]);
        assert_eq!(pieces.len(), 2);
        assert!(pieces[0].1.x < 50.0 && pieces[1].0.x > 50.0);
        let kept: f32 = pieces.iter().map(|(a, b)| (*b - *a).length()).sum();
        // The horizontal chord through a pointy-top hex's center is its flat-to-flat width.
        let chord = 10.0 * 3.0f32.sqrt();
        assert!((kept - (100.0 - chord)).abs() < 0.1);
    }

    #[test]
    fn segment_clear_of_cutters_is_untouched() {
        let cutter = hex(egui::pos2(50.0, 30.0), 10.0);
        let pieces = knock_out_segment(egui::pos2(0.0, 0.0), egui::pos2(100.0, 0.0), &[cutter]);
        assert_eq!(pieces, vec![(egui::pos2(0.0, 0.0), egui::pos2(100.0, 0.0))]);
    }

    #[test]
    fn segment_inside_a_cutter_disappears() {
        let cutter = hex(egui::pos2(50.0, 0.0), 30.0);
        let pieces = knock_out_segment(egui::pos2(40.0, 0.0), egui::pos2(60.0, 0.0), &[cutter]);
        assert!(pieces.is_empty());
    }
}
