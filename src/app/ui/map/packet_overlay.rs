use super::*;

/// Offset badges keep the site's icon and the selected event ring visible.
pub(super) fn paint_traffic_endpoint(painter: &egui::Painter, site: egui::Pos2, sender: bool) {
    let bounds = painter.clip_rect();
    if !bounds.contains(site) {
        return;
    }
    let (text, color) = if sender {
        ("A", egui::Color32::from_rgb(124, 224, 250))
    } else {
        ("B", egui::Color32::from_rgb(135, 239, 199))
    };
    let x = if site.x + 30.0 > bounds.right() {
        -17.0
    } else {
        17.0
    };
    let y = if site.y - 30.0 < bounds.top() {
        17.0
    } else {
        -17.0
    };
    let badge = site + egui::vec2(x, y);
    let ink = egui::Color32::from_rgb(10, 28, 39);
    painter.line_segment([site.lerp(badge, 0.38), badge], (3.0, ink));
    painter.circle(badge, 11.0, color, (1.5, ink));
    painter.text(
        badge,
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(15.0),
        ink,
    );
}

pub(super) fn show_packet_interaction_banner(
    ui: &egui::Ui,
    viewport: egui::Rect,
    interaction: crate::app::packet_delivery::PacketMapInteraction,
) -> bool {
    use crate::app::packet_delivery::PacketMapInteraction;
    let prompt = match interaction {
        PacketMapInteraction::None => return false,
        PacketMapInteraction::PickOrigin => "Click the map to place the Packet Origin (TX)",
        PacketMapInteraction::PickTargetPoint => "Click the map to place the Target Point (RX)",
        PacketMapInteraction::PickTrafficSender => "Pick a sender (A)",
        PacketMapInteraction::PickTrafficRecipient => "Pick a recipient (B)",
        PacketMapInteraction::DrawTargetCircle { center: None, .. } => {
            "Drag on the map (or click center then edge) to draw the Target Circle"
        }
        PacketMapInteraction::DrawTargetCircle {
            center: Some(_), ..
        } => "Move to size radius and click (or release drag) to finish Target Circle",
    };
    let mut cancel = false;
    egui::Area::new(egui::Id::new("packet_delivery_mode_header"))
        .order(egui::Order::Foreground)
        .fixed_pos(egui::pos2(viewport.center().x, viewport.top() + 48.0))
        .pivot(egui::Align2::CENTER_TOP)
        .constrain_to(viewport)
        .show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style())
                .fill(ui.style().visuals.window_fill.gamma_multiply(0.95))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(prompt).strong());
                        if ui
                            .button("Cancel (Esc)")
                            .on_hover_text("Stop picking on the map and keep the current settings.")
                            .clicked()
                        {
                            cancel = true;
                        }
                    });
                });
        });
    cancel
}

pub(super) struct PacketRouteStyle<'a> {
    pub(super) settings: &'a LinkDisplaySettings,
    pub(super) mode: LinkViewMode,
    pub(super) range: Option<ColorRange>,
    pub(super) connectivity: Option<&'a crate::graph::connectivity::ConnectivityScores>,
}

pub(super) fn paint_packet_route(
    painter: &egui::Painter,
    projector: &walkers::Projector,
    mesh: &crate::graph::routing::MeshNetwork,
    origin: (f64, f64),
    route: &PacketRoute,
    style: PacketRouteStyle<'_>,
) {
    let mut points = Vec::with_capacity(route.repeaters.len() + 2);
    points.push((None, origin));
    for &id in &route.repeaters {
        let Some(node) = mesh.get_node(id) else {
            return;
        };
        points.push((Some(id), (node.lat, node.lon)));
    }
    points.push((None, route.target));
    let legs: Vec<_> = points
        .windows(2)
        .zip(&route.hops)
        .map(|(ends, hop)| {
            let [(from, (lat1, lon1)), (to, (lat2, lon2))] = [ends[0], ends[1]];
            let distance = crate::engine::terrain::haversine_distance_m(lat1, lon1, lat2, lon2);
            let score = from
                .zip(to)
                .and_then(|(from, to)| style.connectivity?.link(from, to))
                .map(|score| score.score);
            (
                Position::new(lon1, lat1),
                Position::new(lon2, lat2),
                distance,
                f64::from(hop.margin_db),
                score,
            )
        })
        .collect();
    let range = style.range.unwrap_or_else(|| {
        ColorRange::from_values(legs.iter().map(
            |&(_, _, distance, margin, score)| match style.mode {
                LinkViewMode::ConnectivityPotential => score.unwrap_or(f64::NAN),
                LinkViewMode::Fortuity => style.settings.fortuity_scale.score(distance, margin),
                _ => distance,
            },
        ))
    });
    for (from, to, distance, margin, score) in legs {
        let color = if style.mode == LinkViewMode::ConnectivityPotential {
            if score.is_some() {
                style.settings.potential_color(score, range)
            } else {
                style
                    .settings
                    .color(LinkViewMode::FadeMargin, distance, margin, range)
            }
        } else {
            style.settings.color(style.mode, distance, margin, range)
        };
        paint_dashed_route_link(
            painter,
            projector.project(from).to_pos2(),
            projector.project(to).to_pos2(),
            color,
        );
    }
}

pub(super) fn paint_dashed_route_link(
    painter: &egui::Painter,
    from: egui::Pos2,
    to: egui::Pos2,
    color: egui::Color32,
) {
    if !from.is_finite() || !to.is_finite() {
        return;
    }
    // Leave room beside the regular directional link so the dash gaps remain visible.
    let direction = (to - from).normalized();
    let offset = egui::vec2(-direction.y, direction.x) * 6.0;
    let clip = painter.clip_rect().expand(8.0);
    let Some(geom) = directional_link_geometry(from + offset, to + offset, 7.0, 7.0, clip, None)
    else {
        return;
    };
    let Some((start, end)) = clip_line_to_rect(geom.start, geom.end, clip) else {
        return;
    };
    let width = LINK_BASE_STROKE_WIDTH * LINK_SELECTED_WIDTH_SCALE;
    for (width, color) in [
        (width + 2.0, egui::Color32::from_black_alpha(190)),
        (width, color),
    ] {
        let stroke = egui::Stroke::new(width, color);
        painter.extend(egui::Shape::dashed_line(&[start, end], stroke, 9.0, 6.0));
        painter.line_segment([geom.whisker_start, geom.whisker_end], stroke);
    }
}

pub(super) fn paint_packet_delivery_overlays(
    painter: &egui::Painter,
    projector: &walkers::Projector,
    mesh: &crate::graph::routing::MeshNetwork,
    origin_coords: Option<(f64, f64)>,
    target_coords: Option<(f64, f64)>,
    circle: Option<(f64, f64, f64)>,
    last_result: Option<&crate::app::packet_delivery::PacketDeliveryUiResult>,
) {
    // 1. Target circle ring
    if let Some((clat, clon, radius_m)) = circle {
        const MERCATOR_LIMIT: f64 = 85.051_128_78;
        let destination = |bearing| {
            let (lat, lon) =
                crate::engine::terrain::geodesic_destination(clat, clon, bearing, radius_m);
            let unwrapped_lon = clon + (lon - clon + 180.0).rem_euclid(360.0) - 180.0;
            projector
                .project(walkers::Position::new(
                    unwrapped_lon,
                    lat.clamp(-MERCATOR_LIMIT, MERCATOR_LIMIT),
                ))
                .to_pos2()
        };
        let pts: Vec<egui::Pos2> = (0..=72)
            .map(|i| destination((i as f64 / 72.0) * std::f64::consts::TAU))
            .collect();
        let top_px = pts[0];
        painter.add(egui::Shape::line(
            pts.clone(),
            egui::Stroke::new(4.5, egui::Color32::from_black_alpha(150)),
        ));
        painter.add(egui::Shape::line(
            pts,
            egui::Stroke::new(2.2, egui::Color32::from_rgb(56, 189, 248)),
        ));
        let center_px = projector
            .project(walkers::Position::new(
                clon,
                clat.clamp(-MERCATOR_LIMIT, MERCATOR_LIMIT),
            ))
            .to_pos2();
        painter.circle_filled(center_px, 4.0, egui::Color32::from_rgb(56, 189, 248));
        let label = if radius_m >= 1000.0 {
            format!("Target Circle · r = {:.2} km", radius_m / 1000.0)
        } else {
            format!("Target Circle · r = {:.0} m", radius_m)
        };
        paint_pill_label(
            painter,
            top_px - egui::vec2(0.0, 12.0),
            &label,
            egui::Color32::from_rgb(186, 230, 253),
        );
    }

    // 2. Stage-1 ingress rays from origin to hearing repeaters/nodes
    if let (Some((olat, olon)), Some(res)) = (origin_coords, last_result) {
        let origin_px = projector
            .project(walkers::Position::new(olon, olat))
            .to_pos2();
        let visible = painter.clip_rect().expand(8.0);
        for obs in &res.ingress {
            if obs.is_origin_node || !obs.policy_accepted || obs.ingress_prob <= 0.0 {
                continue;
            }
            let Some(node) = mesh.get_node(obs.node_id) else {
                continue;
            };
            let dst_px = projector
                .project(walkers::Position::new(node.lon, node.lat))
                .to_pos2();
            let color = if obs.ingress_prob >= 0.80 {
                egui::Color32::from_rgb(34, 197, 94)
            } else if obs.ingress_prob >= 0.40 {
                egui::Color32::from_rgb(250, 204, 21)
            } else {
                egui::Color32::from_rgb(249, 115, 22)
            };
            // egui builds every dash eagerly, so an unclipped street-zoom ray many kilometers
            // long would emit thousands of shapes per frame. Dash only the visible part and keep
            // the dash phase anchored at the origin so panning does not make the dashes crawl.
            if let Some((start, end)) = clip_line_to_rect(origin_px, dst_px, visible) {
                const DASH_PX: f32 = 6.0;
                const GAP_PX: f32 = 4.0;
                painter.add(egui::Shape::dashed_line_with_offset(
                    &[start, end],
                    egui::Stroke::new(2.0, color),
                    &[DASH_PX],
                    &[GAP_PX],
                    (start - origin_px).length() % (DASH_PX + GAP_PX),
                ));
            }
            let mid = egui::pos2(
                (origin_px.x + dst_px.x) * 0.5,
                (origin_px.y + dst_px.y) * 0.5,
            );
            if visible.contains(mid) {
                paint_pill_label(
                    painter,
                    mid,
                    &format!("{:.0}%", obs.ingress_prob * 100.0),
                    color,
                );
            }
        }
    }

    // Origin & target markers
    if let Some((olat, olon)) = origin_coords {
        let px = projector
            .project(walkers::Position::new(olon, olat))
            .to_pos2();
        painter.circle_filled(px, 7.5, egui::Color32::from_rgb(59, 130, 246));
        painter.circle_stroke(px, 7.5, egui::Stroke::new(2.0, egui::Color32::WHITE));
        paint_pill_label(
            painter,
            px + egui::vec2(0.0, 16.0),
            "TX Origin",
            egui::Color32::from_rgb(147, 197, 253),
        );
    }

    if let Some((tlat, tlon)) = target_coords {
        let px = projector
            .project(walkers::Position::new(tlon, tlat))
            .to_pos2();
        painter.circle_filled(px, 7.5, egui::Color32::from_rgb(236, 72, 153));
        painter.circle_stroke(px, 7.5, egui::Stroke::new(2.0, egui::Color32::WHITE));
        paint_pill_label(
            painter,
            px + egui::vec2(0.0, 16.0),
            "RX Target",
            egui::Color32::from_rgb(249, 168, 212),
        );
    }
}
