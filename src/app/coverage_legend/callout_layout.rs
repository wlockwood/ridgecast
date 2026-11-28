//! Place cards near their sites, then route leaders through the finished layout.

use egui::{Pos2, Vec2, pos2, vec2};

use super::{CANVAS_MARGIN, CARD_CORNER_RADIUS, CoverageMask, PlacementCost, Rect};
use crate::export_job::ExportControl;

const CARD_GAP: f32 = 14.0;
const ANCHOR_GAP: f32 = 12.0;
const ROUTE_CLEARANCE: f32 = 6.0;
const WAYPOINT_CLEARANCE: f32 = 7.5;
const CURVE_RADIUS: f32 = 14.0;
const LOCAL_LEADER_LIMIT: f32 = 100.0;
/// A card full of strong coverage costs about as much as a 380 px leader.
const COVERAGE_WEIGHT: f32 = 380.0;
const POPULATION_WEIGHT: f32 = 18.0;
const LABEL_CROSSING_COST: f32 = 14.0;

pub(super) struct Callout {
    pub anchor: Pos2,
    pub size: Vec2,
}

impl Callout {
    pub fn anchor_bounds(&self) -> Rect {
        Rect::from_top_left(self.anchor.x, self.anchor.y, (0.0, 0.0)).expanded(ANCHOR_GAP)
    }
}

pub(super) struct PlacedCallout {
    pub index: usize,
    pub rect: Rect,
    pub leader: Vec<Pos2>,
}

pub(super) fn layout(
    callouts: &[Callout],
    canvas: Vec2,
    mask: &CoverageMask,
    reserved: &[Rect],
    control: Option<&ExportControl>,
) -> Vec<PlacedCallout> {
    let mut order: Vec<_> = (0..callouts.len())
        .filter(|&index| {
            let p = callouts[index].anchor;
            (0.0..=canvas.x).contains(&p.x) && (0.0..=canvas.y).contains(&p.y)
        })
        .collect();
    order.sort_by(|&a, &b| {
        let (a, b) = (callouts[a].anchor, callouts[b].anchor);
        a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x))
    });
    let anchors: Vec<_> = order.iter().map(|&index| callouts[index].anchor).collect();

    let layout_cost = |placed: &[PlacedCallout]| {
        let mut cost = PlacementCost::default();
        let mut longest: f32 = 0.0;
        for card in placed {
            let anchor = callouts[card.index].anchor;
            let edge = card.rect.closest_edge_point(anchor);
            let length = anchor.distance(edge);
            longest = longest.max(length);
            cost.link_overlap += mask.links.overlap(card.rect, f32::INFINITY);
            cost.preference +=
                length + map_cost(mask, card.rect) + direction_cost(anchor, edge, canvas);
        }
        cost.preference += longest;
        (cost, longest)
    };
    let mut placed = place_cards(&order, callouts, canvas, mask, &anchors, reserved, control);
    let (cost, longest) = layout_cost(&placed);
    // Give sites at the other end of a crowded cluster first choice of nearby
    // space too. Favor clear links, less obscured coverage, and shorter leaders.
    if placed.len() < order.len() || longest > LOCAL_LEADER_LIMIT || cost.link_overlap > 0.0 {
        order.reverse();
        let reverse = place_cards(&order, callouts, canvas, mask, &anchors, reserved, control);
        if reverse.len() > placed.len()
            || (reverse.len() == placed.len() && layout_cost(&reverse).0 < cost)
        {
            placed = reverse;
        }
    }

    let cards: Vec<_> = reserved
        .iter()
        .copied()
        .chain(placed.iter().map(|card| card.rect))
        .collect();
    for (offset, card) in placed.iter_mut().enumerate() {
        if control.is_some_and(ExportControl::canceled) {
            return Vec::new();
        }
        card.leader = route(
            callouts[card.index].anchor,
            &cards,
            reserved.len() + offset,
            &mask.site_labels,
            canvas,
        );
    }
    placed.retain(|card| !card.leader.is_empty());
    placed
}

fn map_cost(mask: &CoverageMask, rect: Rect) -> f32 {
    mask.coverage_occupancy(rect) * COVERAGE_WEIGHT
        + mask.population_occupancy(rect) * POPULATION_WEIGHT
}

fn direction_cost(anchor: Pos2, edge: Pos2, canvas: Vec2) -> f32 {
    let direction = (edge - anchor).normalized();
    let center = canvas * 0.5;
    let outward = ((anchor.to_vec2() - center) / center).normalized();
    // Comparable to a short detour, and much smaller than the cost of
    // obscuring coverage. Vertical placements remain available in tight spots.
    14.0 * (1.0 - direction.x.abs()) + 8.0 * (1.0 - outward.dot(direction))
}

fn place_cards(
    order: &[usize],
    callouts: &[Callout],
    canvas: Vec2,
    mask: &CoverageMask,
    anchors: &[Pos2],
    reserved: &[Rect],
    control: Option<&ExportControl>,
) -> Vec<PlacedCallout> {
    let mut placed = Vec::with_capacity(order.len());
    for &index in order {
        if control.is_some_and(ExportControl::canceled) {
            break;
        }
        if let Some(rect) = place(
            &callouts[index],
            canvas,
            mask,
            anchors,
            reserved,
            &placed,
            control,
        ) {
            placed.push(PlacedCallout {
                index,
                rect,
                leader: Vec::new(),
            });
        }
    }
    placed
}

fn place(
    callout: &Callout,
    canvas: Vec2,
    mask: &CoverageMask,
    anchors: &[Pos2],
    reserved: &[Rect],
    placed: &[PlacedCallout],
    control: Option<&ExportControl>,
) -> Option<Rect> {
    let Callout { anchor, size } = *callout;
    let min = pos2(CANVAS_MARGIN, CANVAS_MARGIN);
    let max = pos2(canvas.x - CANVAS_MARGIN, canvas.y - CANVAS_MARGIN) - size;
    if min.x > max.x || min.y > max.y {
        return None;
    }
    let center_offset = size * 0.5;
    let local_distance = size.max_elem().max(150.0);
    let nearby: Vec<_> = placed
        .iter()
        .map(|card| card.rect)
        .filter(|rect| rect.distance_to(anchor) <= local_distance)
        .collect();
    let obstacles: Vec<_> = reserved
        .iter()
        .copied()
        .chain(placed.iter().map(|card| card.rect))
        .collect();
    let keep_out: Vec<_> = obstacles
        .iter()
        .map(|rect| rect.expanded(CARD_GAP))
        .collect();
    let routing_obstacles: Vec<_> = obstacles
        .iter()
        .map(|rect| rect.expanded(ROUTE_CLEARANCE))
        .collect();
    let mut best: Option<(PlacementCost, Rect)> = None;
    let consider = |origin: Pos2, best: &mut Option<(PlacementCost, Rect)>| {
        let top_left = origin.clamp(min, max).round();
        let top_left = top_left.clamp(min, max);
        let rect = Rect::from_top_left(top_left.x, top_left.y, (size.x, size.y));
        let symbol_clearance = rect.expanded(2.0);
        if keep_out.iter().any(|other| other.overlaps(rect))
            || anchors
                .iter()
                .any(|&site| rect.distance_to(site) < ANCHOR_GAP)
            || mask
                .site_symbols
                .iter()
                .chain(&mask.site_labels)
                .any(|symbol| symbol.overlaps(symbol_clearance))
        {
            return;
        }
        let limit = best.map_or(f32::INFINITY, |(score, _)| score.link_overlap);
        let link_overlap = mask.links.overlap(rect, limit);
        if link_overlap > limit {
            return;
        }

        let edge = rect.closest_edge_point(anchor);
        let center = top_left + center_offset;
        let own_distance = center.distance(anchor);
        let closest = anchors
            .iter()
            .map(|&site| center.distance(site))
            .fold(own_distance, f32::min);
        // Nearby targets can be only a pixel apart. Treat that as a tie, and
        // strongly discourage cards sitting on the far side of another site.
        let closer_to_another = own_distance - closest;
        let ownership_cost = if closer_to_another > 2.0 {
            32.0 + closer_to_another * 1.5
        } else {
            0.0
        };
        let route_cost = if visible(anchor, edge, &routing_obstacles) {
            0.0
        } else {
            26.0
        };
        let label_cost = if visible(anchor, edge, &mask.site_labels) {
            0.0
        } else {
            LABEL_CROSSING_COST
        };
        let alignment = nearby
            .iter()
            .map(|other| alignment_bonus(rect, *other))
            .fold(0.0, f32::max);
        let score = PlacementCost {
            link_overlap,
            preference: anchor.distance(edge)
                + own_distance * 0.15
                + ownership_cost
                + map_cost(mask, rect)
                + direction_cost(anchor, edge, canvas)
                + mask.line_occupancy((anchor.x, anchor.y), (edge.x, edge.y)) * 8.0
                + route_cost
                + label_cost
                - alignment,
        };
        if best.is_none_or(|(previous, _)| score < previous) {
            *best = Some((score, rect));
        }
    };

    // Offset from the card's perimeter instead of its center, so a long card
    // can still sit a short distance above or below its site.
    for gap in [14.0, 26.0, 48.0, 80.0, 132.0, 216.0] {
        for step in 0..16 {
            let angle = std::f32::consts::TAU * step as f32 / 16.0 - std::f32::consts::FRAC_PI_2;
            let unit = Vec2::angled(angle);
            let perimeter = (center_offset.x / unit.x.abs()).min(center_offset.y / unit.y.abs());
            consider(anchor + unit * (perimeter + gap) - center_offset, &mut best);
        }
    }

    // Align the edges of nearby cards, including cards with different widths.
    // Each row or column offers positions adjacent to the other card and at
    // the target's coordinate along that row or column.
    // Round outward so a fractional card dimension still leaves the full gap.
    for rect in nearby.iter().copied() {
        let x = [rect.min_x, rect.max_x - size.x];
        let y = [rect.min_y, rect.max_y - size.y];
        let above = (rect.min_y - CARD_GAP - size.y).floor();
        let below = (rect.max_y + CARD_GAP).ceil();
        let left = (rect.min_x - CARD_GAP - size.x).floor();
        let right = (rect.max_x + CARD_GAP).ceil();
        for x in x {
            consider(pos2(x, above), &mut best);
            consider(pos2(x, below), &mut best);
            consider(pos2(x, anchor.y - center_offset.y), &mut best);
        }
        for y in y {
            consider(pos2(left, y), &mut best);
            consider(pos2(right, y), &mut best);
            consider(pos2(anchor.x - center_offset.x, y), &mut best);
            consider(pos2(anchor.x - ANCHOR_GAP - size.x, y), &mut best);
            consider(pos2(anchor.x + ANCHOR_GAP, y), &mut best);
        }
    }

    // Try the rest of the canvas before accepting a long leader or covering a
    // link or substantial coverage. The gaps between the local angles may hide an opening.
    if best.is_none_or(|(score, rect)| {
        score.link_overlap > 0.0
            || rect.distance_to(anchor) > LOCAL_LEADER_LIMIT
            || mask.coverage_occupancy(rect) > 0.08
    }) {
        let span = max - min;
        let step = (span.max_elem() / 80.0).max(4.0);
        for row in 0..=(span.y / step).ceil() as usize {
            if control.is_some_and(ExportControl::canceled) {
                return None;
            }
            for column in 0..=(span.x / step).ceil() as usize {
                consider(
                    min + vec2(column as f32 * step, row as f32 * step),
                    &mut best,
                );
            }
        }
    }
    best.map(|(_, rect)| rect)
}

fn alignment_bonus(rect: Rect, other: Rect) -> f32 {
    let x_gap = (rect.min_x - other.max_x).max(other.min_x - rect.max_x);
    let y_gap = (rect.min_y - other.max_y).max(other.min_y - rect.max_y);
    let x_edges = (rect.min_x - other.min_x)
        .abs()
        .min((rect.max_x - other.max_x).abs());
    let y_edges = (rect.min_y - other.min_y)
        .abs()
        .min((rect.max_y - other.max_y).abs());
    let gap = if x_edges <= 1.0 && y_gap >= 0.0 {
        y_gap
    } else if y_edges <= 1.0 && x_gap >= 0.0 {
        x_gap
    } else {
        return 0.0;
    };
    (22.0 - (gap - CARD_GAP).abs() * 0.12).max(0.0)
}

/// Prefer a short label-free detour. If the only clear route is much longer,
/// keep the shorter leader and let the foreground labels cover the crossings.
fn route(anchor: Pos2, cards: &[Rect], target: usize, labels: &[Rect], canvas: Vec2) -> Vec<Pos2> {
    let baseline = route_clear(anchor, cards, target, &[], canvas);
    let crosses = |path: &[Pos2], label: Rect| {
        let label = label.expanded(1.5);
        path.windows(2)
            .any(|pair| label.intersects_segment(pair[0], pair[1]))
    };
    let crossings = labels
        .iter()
        .filter(|&&label| crosses(&baseline, label))
        .count();
    if crossings == 0 {
        return baseline;
    }
    let corridor = egui::Rect::from_points(&baseline)
        .expand(36.0)
        .intersect(egui::Rect::from_min_size(Pos2::ZERO, canvas));
    let corridor = Rect {
        min_x: corridor.min.x,
        min_y: corridor.min.y,
        max_x: corridor.max.x,
        max_y: corridor.max.y,
    };
    let nearby = labels
        .iter()
        .copied()
        .filter(|label| label.expanded(3.0).distance_to(anchor) > 0.0 && label.overlaps(corridor));
    let mut nearby: Vec<_> = nearby.collect();
    nearby.sort_by_key(|&label| !crosses(&baseline, label));
    nearby.truncate(20);
    let detour = route_clear(anchor, cards, target, &nearby, canvas);
    let length = |path: &[Pos2]| {
        path.windows(2)
            .map(|pair| pair[0].distance(pair[1]))
            .sum::<f32>()
    };
    if !detour.is_empty()
        && length(&detour) <= length(&baseline) * 1.25 + 28.0
        && labels
            .iter()
            .filter(|&&label| crosses(&detour, label))
            .count()
            < crossings
    {
        return detour;
    }
    baseline
}

/// A clear direct leader wins. Obstacle corners provide waypoints when the
/// leader needs to reach a different edge or bend around a card or label.
fn route_clear(
    anchor: Pos2,
    cards: &[Rect],
    target: usize,
    labels: &[Rect],
    canvas: Vec2,
) -> Vec<Pos2> {
    let rect = cards[target];
    let others: Vec<_> = cards
        .iter()
        .enumerate()
        .filter(|&(index, _)| index != target)
        .map(|(_, rect)| rect.expanded(ROUTE_CLEARANCE))
        .chain(labels.iter().map(|rect| rect.expanded(3.0)))
        .collect();
    let inset = CARD_CORNER_RADIUS;
    let x = anchor.x.clamp(rect.min_x + inset, rect.max_x - inset);
    let y = anchor.y.clamp(rect.min_y + inset, rect.max_y - inset);
    let ports = [
        (pos2(x, rect.min_y), vec2(0.0, -1.0)),
        (pos2(x, rect.max_y), vec2(0.0, 1.0)),
        (pos2(rect.min_x, y), vec2(-1.0, 0.0)),
        (pos2(rect.max_x, y), vec2(1.0, 0.0)),
    ];
    if let Some(edge) = ports
        .iter()
        .map(|&(edge, normal)| (edge, (anchor - edge).dot(normal)))
        .filter(|&(edge, side)| side > 0.0 && visible(anchor, edge, &others))
        .map(|(edge, _)| edge)
        .min_by(|a, b| anchor.distance_sq(*a).total_cmp(&anchor.distance_sq(*b)))
    {
        return vec![anchor, edge];
    }

    let mut obstacles = others;
    obstacles.push(rect.expanded(ROUTE_CLEARANCE));
    let mut points = vec![anchor];
    points.extend(
        ports
            .iter()
            .map(|&(edge, normal)| edge + normal * WAYPOINT_CLEARANCE),
    );
    points.extend(
        cards
            .iter()
            .flat_map(|rect| rect.expanded(WAYPOINT_CLEARANCE).corners()),
    );
    points.extend(
        labels
            .iter()
            .flat_map(|rect| rect.expanded(5.0).corners())
            .filter(|point| {
                (0.0..=canvas.x).contains(&point.x) && (0.0..=canvas.y).contains(&point.y)
            }),
    );
    let path = shortest_path(&points, &obstacles, ports.len());
    if let Some(&port) = path.last() {
        let mut route: Vec<_> = path.into_iter().map(|index| points[index]).collect();
        route.push(ports[port - 1].0);
        return round_corners(&route, cards, labels);
    }
    Vec::new()
}

/// The first point is the anchor and the next `port_count` points all lead to
/// the card with the same final length. Stop at the first port Dijkstra visits.
fn shortest_path(points: &[Pos2], obstacles: &[Rect], port_count: usize) -> Vec<usize> {
    let mut distances = vec![f32::INFINITY; points.len()];
    let mut previous = vec![None; points.len()];
    let mut visited = vec![false; points.len()];
    distances[0] = 0.0;

    while let Some(current) = (0..points.len())
        .filter(|&index| !visited[index] && distances[index].is_finite())
        .min_by(|&a, &b| distances[a].total_cmp(&distances[b]))
    {
        if (1..=port_count).contains(&current) {
            let mut path = Vec::new();
            let mut cursor = Some(current);
            while let Some(index) = cursor {
                path.push(index);
                cursor = previous[index];
            }
            path.reverse();
            return path;
        }
        visited[current] = true;
        for (next, &point) in points.iter().enumerate() {
            let distance = distances[current] + points[current].distance(point);
            if !visited[next]
                && distance < distances[next]
                && visible(points[current], point, obstacles)
            {
                distances[next] = distance;
                previous[next] = Some(current);
            }
        }
    }
    Vec::new()
}

fn visible(from: Pos2, to: Pos2, obstacles: &[Rect]) -> bool {
    !obstacles
        .iter()
        .any(|rect| rect.intersects_segment(from, to))
}

/// Round each turn with a quadratic curve. Use a smaller radius if the wider
/// curve would cut back into a card or its stroke clearance.
fn round_corners(path: &[Pos2], cards: &[Rect], labels: &[Rect]) -> Vec<Pos2> {
    let obstacles: Vec<_> = cards
        .iter()
        .chain(labels)
        .map(|rect| rect.expanded(2.0))
        .collect();
    let mut rounded = vec![path[0]];
    for window in path.windows(3) {
        let (before, corner, after) = (window[0], window[1], window[2]);
        let incoming = before - corner;
        let outgoing = after - corner;
        let radius = CURVE_RADIUS
            .min(incoming.length() * 0.5)
            .min(outgoing.length() * 0.5);
        let curve = [1.0, 0.5, 0.25]
            .into_iter()
            .map(|scale| {
                let start = corner + incoming.normalized() * (radius * scale);
                let end = corner + outgoing.normalized() * (radius * scale);
                std::array::from_fn::<_, 9, _>(|step| {
                    let t = step as f32 / 8.0;
                    start.lerp(corner, t).lerp(corner.lerp(end, t), t)
                })
            })
            .find(|points| {
                points
                    .windows(2)
                    .all(|pair| visible(pair[0], pair[1], &obstacles))
            });
        match curve {
            Some(points) => rounded.extend(points),
            None => rounded.push(corner),
        }
    }
    rounded.push(path[path.len() - 1]);
    rounded
}

impl Rect {
    fn expanded(self, margin: f32) -> Self {
        Self {
            min_x: self.min_x - margin,
            min_y: self.min_y - margin,
            max_x: self.max_x + margin,
            max_y: self.max_y + margin,
        }
    }

    fn closest_edge_point(self, point: Pos2) -> Pos2 {
        pos2(
            point.x.clamp(self.min_x, self.max_x),
            point.y.clamp(self.min_y, self.max_y),
        )
    }

    fn distance_to(self, point: Pos2) -> f32 {
        self.closest_edge_point(point).distance(point)
    }

    fn corners(self) -> [Pos2; 4] {
        [
            pos2(self.min_x, self.min_y),
            pos2(self.max_x, self.min_y),
            pos2(self.min_x, self.max_y),
            pos2(self.max_x, self.max_y),
        ]
    }

    fn intersects_segment(self, from: Pos2, to: Pos2) -> bool {
        let delta = to - from;
        let (mut enter, mut leave) = (0.0_f32, 1.0_f32);
        for (start, step, min, max) in [
            (from.x, delta.x, self.min_x, self.max_x),
            (from.y, delta.y, self.min_y, self.max_y),
        ] {
            if step == 0.0 {
                if start < min || start > max {
                    return false;
                }
            } else {
                let a = (min - start) / step;
                let b = (max - start) / step;
                enter = enter.max(a.min(b));
                leave = leave.min(a.max(b));
            }
        }
        enter <= leave
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearby_cards_align_and_each_stays_closer_to_its_own_site() {
        let geometry =
            crate::app::coverage_export::plan_viewport((-122.4, 47.55, -122.0, 47.7), 11.0, 1.0)
                .unwrap();
        let mask = CoverageMask::build(&geometry, &[], &[], 1.0);
        let callouts = [
            Callout {
                anchor: pos2(180.0, 130.0),
                size: vec2(90.0, 42.0),
            },
            Callout {
                anchor: pos2(288.0, 138.0),
                size: vec2(94.0, 42.0),
            },
        ];
        let placed = layout(
            &callouts,
            vec2(geometry.width as f32, geometry.height as f32),
            &mask,
            &[],
            None,
        );
        assert_eq!(placed.len(), 2);
        assert!(!placed[0].rect.overlaps(placed[1].rect));
        assert_eq!(
            placed[0].rect.min_y, placed[1].rect.min_y,
            "{:?}, {:?}",
            placed[0].rect, placed[1].rect
        );
        for card in placed {
            let own = callouts[card.index].anchor;
            let other = callouts[1 - card.index].anchor;
            let center = pos2(
                (card.rect.min_x + card.rect.max_x) * 0.5,
                (card.rect.min_y + card.rect.max_y) * 0.5,
            );
            assert!(center.distance(own) < center.distance(other));
            assert_eq!(card.leader[0], own);
            assert!(card.rect.distance_to(own) < 30.0);
        }
    }

    #[test]
    fn leader_curves_around_an_intervening_card() {
        let anchor = pos2(30.0, 80.0);
        let blocker = Rect::from_top_left(65.0, 40.0, (70.0, 80.0));
        let target = Rect::from_top_left(170.0, 55.0, (70.0, 50.0));
        let leader = route(anchor, &[blocker, target], 1, &[], vec2(260.0, 200.0));
        assert_eq!(leader.first(), Some(&anchor));
        assert!(leader.len() > 9, "expected rounded turns in {leader:?}");
        let edge = *leader.last().unwrap();
        assert_eq!(target.distance_to(edge), 0.0);
        assert!(blocker.intersects_segment(anchor, edge));
        assert!(
            leader
                .windows(2)
                .all(|pair| { !blocker.expanded(2.0).intersects_segment(pair[0], pair[1]) })
        );
    }

    #[test]
    fn a_leader_takes_a_short_detour_around_a_site_label() {
        let anchor = pos2(20.0, 80.0);
        let target = Rect::from_top_left(100.0, 55.0, (70.0, 50.0));
        let label = Rect::from_top_left(45.0, 74.0, (35.0, 12.0));
        let leader = route(anchor, &[target], 0, &[label], vec2(200.0, 160.0));
        assert_eq!(leader.first(), Some(&anchor));
        assert!(leader.len() > 2);
        assert!(
            leader
                .windows(2)
                .all(|pair| !label.intersects_segment(pair[0], pair[1]))
        );
    }

    #[test]
    fn a_label_containing_the_anchor_still_gets_a_leader() {
        let anchor = pos2(20.0, 80.0);
        let target = Rect::from_top_left(100.0, 55.0, (70.0, 50.0));
        let label = Rect::from_top_left(10.0, 74.0, (35.0, 12.0));
        let leader = route(anchor, &[target], 0, &[label], vec2(200.0, 160.0));
        assert_eq!(leader, [anchor, pos2(target.min_x, anchor.y)]);
    }

    #[test]
    fn similar_positions_favor_open_land_over_populated_land() {
        let geometry =
            crate::app::coverage_export::plan_viewport((-122.4, 47.55, -122.0, 47.7), 11.0, 1.0)
                .unwrap();
        let mut mask = CoverageMask::build(&geometry, &[], &[], 1.0);
        let anchor = pos2(180.0, 140.0);
        let (_, dividing_lat) = geometry.to_lon_lat(f64::from(anchor.x), f64::from(anchor.y));
        mask.sample_population(geometry, &ExportControl::default(), |lat, _| {
            Some(if lat > dividing_lat { 3500.0 } else { 0.0 })
        });
        let placed = layout(
            &[Callout {
                anchor,
                size: vec2(80.0, 40.0),
            }],
            vec2(geometry.width as f32, geometry.height as f32),
            &mask,
            &[],
            None,
        );
        assert_eq!(placed.len(), 1);
        assert!(placed[0].rect.min_y > anchor.y);
        assert!(placed[0].rect.distance_to(anchor) < 25.0);
    }

    #[test]
    fn callouts_leave_room_for_wide_rendered_site_labels() {
        let geometry =
            crate::app::coverage_export::plan_viewport((-122.4, 47.55, -122.2, 47.7), 11.0, 1.0)
                .unwrap();
        let mut mask = CoverageMask::build(&geometry, &[], &[], 1.0);
        let label = Rect::from_top_left(90.0, 110.0, (250.0, 30.0));
        mask.set_site_label_bounds(vec![label]);
        let callouts = [Callout {
            anchor: pos2(200.0, 150.0),
            size: vec2(84.0, 42.0),
        }];
        let placed = layout(
            &callouts,
            vec2(geometry.width as f32, geometry.height as f32),
            &mask,
            &[],
            None,
        );
        assert_eq!(placed.len(), 1);
        assert!(!label.overlaps(placed[0].rect));
    }

    #[test]
    fn clear_space_favors_callouts_to_the_outside_of_each_site() {
        let canvas = vec2(800.0, 520.0);
        let geometry = crate::app::coverage_export::ViewportGeometry {
            width: 800,
            height: 520,
            world_size: 1024.0,
            x0: 0.0,
            y0: 0.0,
        };
        let mask = CoverageMask::build(&geometry, &[], &[], 1.0);
        for (x, outward) in [(220.0, -1.0), (580.0, 1.0)] {
            let anchor = pos2(x, 260.0);
            let callout = Callout {
                anchor,
                size: vec2(150.0, 56.0),
            };
            let cards = layout(&[callout], canvas, &mask, &[], None);
            let rect = cards[0].rect;
            assert!(rect.min_y < anchor.y && anchor.y < rect.max_y);
            assert!((rect.closest_edge_point(anchor).x - anchor.x) * outward > 0.0);
        }
    }
}
