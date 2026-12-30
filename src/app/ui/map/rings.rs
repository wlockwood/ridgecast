//! Paint cached geographic circles. The worker owns sampling and overlap tests.
use super::*;
use crate::app::range_rings::{RangeRingCache, RangeRingGeomKey, RangeRingNodeKey};
use crate::app::units::UnitSystem;
use crate::graph::routing::MeshNetwork;
use std::collections::HashSet;

const MAX_RINGS: usize = 512;

/// Use a fixed iteration count so tiny spacing cannot stall floating-point
/// addition. Thin dense sets evenly, including the last complete interval.
fn distances(spacing: f64, limit: f64, budget: usize) -> impl Iterator<Item = f64> {
    let count = crate::app::range_rings::range_circle_count(spacing, limit);
    let n = count.min(budget as u64);
    (1..=n)
        .map(move |i| spacing * ((i as u128 * count as u128 / n as u128) as f64))
        .filter(move |r| r.is_finite() && *r <= limit + 0.001)
}

pub(super) struct RingView<'a> {
    pub(super) projector: &'a walkers::Projector,
    pub(super) units: UnitSystem,
    pub(super) mesh: &'a MeshNetwork,
    pub(super) expanded_ranges: &'a std::collections::HashMap<NodeId, f64>,
}

impl RingView<'_> {
    pub(super) fn circles(
        &self,
        ui: &egui::Ui,
        nodes: &[&NodeProfile],
        cache: &mut RangeRingCache,
    ) {
        let projector = self.projector;
        let mut keys = Vec::new();
        for node in nodes.iter().filter(|node| !node.hidden) {
            let Some(cfg) = &node.range_circles else {
                continue;
            };
            for r in distances(cfg.spacing_m, cfg.max_distance_m, MAX_RINGS - keys.len()) {
                keys.push(RangeRingNodeKey {
                    id: node.id,
                    lat_bits: node.lat.to_bits(),
                    lon_bits: node.lon.to_bits(),
                    range_bits: r.to_bits(),
                    label: String::new(),
                });
            }
            if keys.len() == MAX_RINGS {
                break;
            }
        }
        let key = RangeRingGeomKey {
            nodes: keys,
            default_range_bits: 0,
        };
        for ring in cache.frame(ui.ctx(), key, false) {
            let Some(cfg) = self
                .mesh
                .get_node(ring.id)
                .and_then(|n| n.range_circles.as_ref())
            else {
                continue;
            };
            let r = ring.range_m;
            let fill_color = egui::Color32::from_rgba_unmultiplied(
                cfg.color[0],
                cfg.color[1],
                cfg.color[2],
                cfg.color[3],
            );
            let outline_color = egui::Color32::from_rgba_unmultiplied(
                cfg.outline_color[0],
                cfg.outline_color[1],
                cfg.outline_color[2],
                cfg.outline_color[3],
            );

            let screen_points: Vec<_> = ring
                .points
                .iter()
                .map(|&(lat, lon)| projector.project(Position::new(lon, lat)).to_pos2())
                .collect();
            let top_screen = screen_points.first().copied().unwrap_or_default();
            // Outer contrasting outline
            if cfg.outline_width > 0.0 {
                ui.painter().add(egui::Shape::closed_line(
                    screen_points.clone(),
                    egui::Stroke::new(cfg.outline_width.min(64.0), outline_color),
                ));
            }
            // Inner circle line with chosen color
            if cfg.line_width > 0.0 {
                ui.painter().add(egui::Shape::closed_line(
                    screen_points,
                    egui::Stroke::new(cfg.line_width.min(64.0), fill_color),
                ));
            }

            let label_opt = cfg
                .distance_labels
                .format_distance_in(r, self.units.prefers_feet());

            if let Some(label_text) = label_opt {
                let label_pos = egui::pos2(top_screen.x, top_screen.y - 3.0);
                let font_id = egui::FontId::proportional(cfg.text_size.clamp(6.0, 96.0));

                if cfg.outline_width > 0.0 {
                    let outline_r = (cfg.outline_width * 0.5).clamp(0.5, 8.0);
                    let steps = (outline_r.ceil() as usize).max(1);
                    for step in 1..=steps {
                        let r = (step as f32 / steps as f32) * outline_r;
                        let num_samples = 8 * step;
                        for i in 0..num_samples {
                            let angle = (i as f32 / num_samples as f32) * std::f32::consts::TAU;
                            let offset = egui::vec2(angle.cos() * r, angle.sin() * r);
                            ui.painter().text(
                                label_pos + offset,
                                egui::Align2::CENTER_BOTTOM,
                                &label_text,
                                font_id.clone(),
                                outline_color,
                            );
                        }
                    }
                }
                ui.painter().text(
                    label_pos,
                    egui::Align2::CENTER_BOTTOM,
                    label_text,
                    font_id,
                    fill_color,
                );
            }
        }
    }

    pub(super) fn limits(
        &self,
        ui: &egui::Ui,
        nodes: &[&NodeProfile],
        selected_nodes: &HashSet<NodeId>,
        cache: &mut RangeRingCache,
        default_range: f64,
        hover: Option<egui::Pos2>,
    ) {
        let projector = self.projector;
        // For each selected node, draw a ring at its max coverage test distance.
        // Where rings from multiple selected nodes overlap, only the outer
        // (union) boundary gets the thick black+white glow treatment; the
        // arcs that fall inside another selected node's ring are drawn as
        // faint thin lines, producing a Venn-diagram-like overlap.
        // The ring geometry (including the union/overlap split) is cached by
        // `range_ring_cache`, keyed on node positions and ranges.
        let mut key_nodes = Vec::new();
        for node in nodes {
            if key_nodes.len() == MAX_RINGS {
                break;
            }
            if node.hidden || !selected_nodes.contains(&node.id) {
                continue;
            }
            let range_m = self
                .expanded_ranges
                .get(&node.id)
                .copied()
                .unwrap_or_else(|| node.coverage_range_m.unwrap_or(default_range));
            if range_m <= 0.0 {
                continue;
            }
            key_nodes.push(crate::app::range_rings::RangeRingNodeKey {
                id: node.id,
                lat_bits: node.lat.to_bits(),
                lon_bits: node.lon.to_bits(),
                range_bits: range_m.to_bits(),
                label: node.active_name().to_string(),
            });
        }

        let key = crate::app::range_rings::RangeRingGeomKey {
            default_range_bits: default_range.to_bits(),
            nodes: key_nodes,
        };

        let rings = cache.frame(ui.ctx(), key, true);
        let glow_black = egui::Color32::from_black_alpha(70);
        let core_black = egui::Color32::BLACK;
        let faint_color = egui::Color32::from_rgba_unmultiplied(128, 128, 128, 140);

        for ring in rings {
            for chain in &ring.outer_chains {
                if chain.len() >= 2 {
                    let screen: Vec<egui::Pos2> = chain
                        .iter()
                        .map(|&(lat, lon)| projector.project(Position::new(lon, lat)).to_pos2())
                        .collect();
                    ui.painter().add(egui::Shape::line(
                        screen.clone(),
                        egui::Stroke::new(3.0, glow_black),
                    ));
                    ui.painter().add(egui::Shape::line(
                        screen,
                        egui::Stroke::new(0.75, core_black),
                    ));
                }
            }
            for chain in &ring.faint_chains {
                if chain.len() >= 2 {
                    let screen: Vec<egui::Pos2> = chain
                        .iter()
                        .map(|&(lat, lon)| projector.project(Position::new(lon, lat)).to_pos2())
                        .collect();
                    ui.painter().add(egui::Shape::line(
                        screen,
                        egui::Stroke::new(0.5, faint_color),
                    ));
                }
            }
        }

        // Hover tooltip: report which node a ring belongs to and its
        // coverage test distance, e.g. "Node 1 - 5km limit".
        if let Some(hover) = hover {
            const HOVER_THRESHOLD_PX: f32 = 6.0;
            let mut best: Option<(f32, &crate::app::range_rings::GeographicRing)> = None;
            for ring in rings {
                let n = ring.points.len();
                let Some(&(lat, lon)) = ring.points.first() else {
                    continue;
                };
                let mut previous = projector.project(Position::new(lon, lat)).to_pos2();
                for i in 0..n {
                    let p0 = previous;
                    let p1 = projector
                        .project(Position::new(
                            ring.points[(i + 1) % n].1,
                            ring.points[(i + 1) % n].0,
                        ))
                        .to_pos2();
                    previous = p1;
                    let seg = p1 - p0;
                    let len_sq = seg.length_sq();
                    let t = if len_sq > 0.0 {
                        ((hover - p0).dot(seg) / len_sq).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let closest = p0 + seg * t;
                    let dist = (hover - closest).length();
                    if dist < HOVER_THRESHOLD_PX && best.as_ref().is_none_or(|(bd, _)| dist < *bd) {
                        best = Some((dist, ring));
                    }
                }
            }

            if let Some((_, ring)) = best {
                let distance_label = self.units.distance(ring.range_m);
                let layer_id =
                    egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("coverage_ring_hover"));
                show_tooltip_at_pointer(
                    ui.ctx(),
                    layer_id,
                    egui::Id::new("coverage_ring_hover_id"),
                    |ui| {
                        ui.label(format!(
                            "{} · {} evaluation radius",
                            ring.label, distance_label
                        ));
                        if self.expanded_ranges.contains_key(&ring.id) {
                            let requested = self
                                .mesh
                                .get_node(ring.id)
                                .and_then(|node| node.coverage_range_m)
                                .unwrap_or(default_range);
                            ui.label(format!(
                                "Adaptive coverage expanded this circle from {}.",
                                self.units.distance(requested)
                            ));
                        }
                        ui.label("Coverage is evaluated as far as this circle.");
                    },
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dense_circles_are_bounded_and_keep_the_outer_interval() {
        assert_eq!(distances(2., 9., 512).collect::<Vec<_>>(), [2., 4., 6., 8.]);
        assert_eq!(distances(100., 200_000., MAX_RINGS).count(), MAX_RINGS);
        assert_eq!(distances(100., 200_000., MAX_RINGS).last(), Some(200_000.));
        assert_eq!(distances(100., 200_000., 0).next(), None);
        for bad in [f64::INFINITY, f64::NAN, 0., -0.1, f64::MIN_POSITIVE] {
            assert_eq!(distances(bad, 100., 512).next(), None);
            assert_eq!(distances(100., bad, 512).next(), None);
        }
    }
}
