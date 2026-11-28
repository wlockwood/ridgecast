//! Geographic framing for newly added sites, independent of RF evaluation range.

use crate::graph::models::NodeProfile;
use crate::graph::routing::MeshNetwork;
use eframe::egui;
use walkers::Position;

const MERCATOR_CIRCUMFERENCE_M: f64 = 40_075_016.685_578_49;
const MIN_CONTEXT_RADIUS_M: f64 = 2000.0;
// With the 20% framing margin, this shows at most 20 km on the shorter axis.
const MAX_CONTEXT_RADIUS_M: f64 = 8000.0;

pub(super) struct AddedNodeView {
    pub center: Position,
    pub zoom: f64,
}

pub(super) fn calculate_added_node_view(
    nodes: &[NodeProfile],
    mesh: &MeshNetwork,
    viewport: egui::Vec2,
) -> Option<AddedNodeView> {
    let first = nodes.first()?;
    let valid = |node: &NodeProfile| {
        node.lat.is_finite()
            && node.lon.is_finite()
            && (-90.0..=90.0).contains(&node.lat)
            && (-180.0..=180.0).contains(&node.lon)
    };
    if !nodes.iter().all(valid) {
        return None;
    }
    let width = f64::from(viewport.x).max(100.0);
    let height = f64::from(viewport.y).max(100.0);
    let context_zoom = |lat: f64, radius_m: f64| {
        let ground_scale = MERCATOR_CIRCUMFERENCE_M * lat.to_radians().cos();
        ((width.min(height) * 0.8 * ground_scale) / (256.0 * 2.0 * radius_m))
            .log2()
            .clamp(2.0, 15.0)
    };

    let (center, zoom) = if let [node] = nodes {
        // Walkers uses an unwrapped Mercator map: a neighbor on the other side
        // of the date line cannot appear beside this site in the same viewport.
        let nearest_m = mesh
            .nodes()
            .filter(|nearby| {
                nearby.id != node.id
                    && nearby.enabled
                    && !nearby.hidden
                    && valid(nearby)
                    && (nearby.lon - node.lon).abs() <= 180.0
            })
            .map(|nearby| {
                crate::engine::terrain::haversine_distance_m(
                    node.lat, node.lon, nearby.lat, nearby.lon,
                )
            })
            .filter(|distance| (1.0..=MAX_CONTEXT_RADIUS_M).contains(distance))
            .min_by(f64::total_cmp);
        let radius_m = nearest_m
            .unwrap_or(MIN_CONTEXT_RADIUS_M)
            .max(MIN_CONTEXT_RADIUS_M);
        (
            Position::new(node.lon, node.lat),
            context_zoom(node.lat, radius_m),
        )
    } else {
        let mut min_lon = first.lon;
        let mut max_lon = first.lon;
        let mut min_lat = first.lat;
        let mut max_lat = first.lat;
        for node in &nodes[1..] {
            min_lon = min_lon.min(node.lon);
            max_lon = max_lon.max(node.lon);
            min_lat = min_lat.min(node.lat);
            max_lat = max_lat.max(node.lat);
        }
        // Match the marker projection, including accepted coordinates beyond
        // the basemap's usual latitude limit, so those sites stay in view.
        let north_y = max_lat.to_radians().tan().asinh();
        let south_y = min_lat.to_radians().tan().asinh();
        let lat = if min_lat == max_lat {
            min_lat
        } else {
            ((north_y + south_y) * 0.5).sinh().atan().to_degrees()
        };
        let lon = (min_lon + max_lon) * 0.5;
        let dx = (max_lon - min_lon) / 360.0;
        let dy = (north_y - south_y).abs() / std::f64::consts::TAU;
        let zoom_x = (width * 0.8 / (256.0 * dx)).log2();
        let zoom_y = (height * 0.8 / (256.0 * dy)).log2();
        let fit_zoom = zoom_x.min(zoom_y).clamp(0.0, 15.0);
        // Fit every new position, but retain geographic context even when
        // several records land on the same point or a very small cluster.
        (
            Position::new(lon, lat),
            fit_zoom.min(context_zoom(lat, MIN_CONTEXT_RADIUS_M)),
        )
    };
    Some(AddedNodeView { center, zoom })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::models::NodeProfile;
    use crate::graph::routing::MeshNetwork;
    use eframe::egui;

    fn node(id: u32, lat: f64, lon: f64, range_m: f64) -> NodeProfile {
        NodeProfile {
            id,
            lat,
            lon,
            coverage_range_m: Some(range_m),
            ..Default::default()
        }
    }

    // Ground span at the center latitude, derived from Web Mercator's world size.
    fn short_ground_span(view: &AddedNodeView, viewport: egui::Vec2) -> f64 {
        f64::from(viewport.min_elem()) * 40_075_016.686 * view.center.y().to_radians().cos()
            / (256.0 * 2.0_f64.powf(view.zoom))
    }

    #[test]
    fn isolated_site_is_locatable_regardless_of_coverage_range() {
        let viewport = egui::vec2(1000.0, 600.0);
        for range_m in [0.0, 100.0, 50_000.0, 500_000.0] {
            let added = node(1, 47.62, -122.35, range_m);
            let view = calculate_added_node_view(&[added], &MeshNetwork::new(), viewport).unwrap();
            let span = short_ground_span(&view, viewport);
            assert!(
                (4000.0..=6000.0).contains(&span),
                "range={range_m}, span={span}"
            );
            assert!((view.center.x() + 122.35).abs() < 1e-9);
            assert!((view.center.y() - 47.62).abs() < 1e-9);
            assert!(view.zoom < 15.0);
        }
    }

    #[test]
    fn nearby_visible_site_provides_context_without_a_remote_site() {
        let viewport = egui::vec2(1000.0, 600.0);
        let added = node(1, 0.0, 0.0, 100.0);
        let mut mesh = MeshNetwork::new();
        mesh.add_node(added.clone()); // The add flows insert before framing.
        mesh.add_node(node(2, 0.0, 0.054, 500_000.0)); // About 6 km east.
        mesh.add_node(node(3, 20.0, 20.0, 500_000.0));
        let view = calculate_added_node_view(&[added], &mesh, viewport).unwrap();
        let span = short_ground_span(&view, viewport);
        assert!((13_000.0..=20_000.0).contains(&span), "span={span}");
        assert_eq!(view.center, walkers::Position::new(0.0, 0.0));
        let screen_offset = 0.054 / 360.0 * 256.0 * 2.0_f64.powf(view.zoom);
        assert!(screen_offset < f64::from(viewport.x) * 0.4);
    }

    #[test]
    fn hidden_disabled_colocated_and_remote_sites_do_not_expand_the_view() {
        let viewport = egui::vec2(600.0, 1000.0);
        let added = node(1, 0.0, 0.0, 50_000.0);
        let mut mesh = MeshNetwork::new();
        let mut hidden = node(2, 0.05, 0.0, 50_000.0);
        hidden.hidden = true;
        mesh.add_node(hidden);
        let mut disabled = node(3, 0.0, 0.05, 50_000.0);
        disabled.enabled = false;
        mesh.add_node(disabled);
        mesh.add_node(node(4, 0.0, 0.0, 50_000.0));
        mesh.add_node(node(5, 1.0, 1.0, 50_000.0));
        let view = calculate_added_node_view(&[added], &mesh, viewport).unwrap();
        assert!((4000.0..=6000.0).contains(&short_ground_span(&view, viewport)));
    }

    #[test]
    fn latitude_and_viewport_size_preserve_geographic_context() {
        for lat in [0.0, 47.62, 80.0] {
            let added = node(1, lat, 10.0, 0.0);
            let mut zooms = Vec::new();
            for viewport in [egui::vec2(320.0, 240.0), egui::vec2(1600.0, 1200.0)] {
                let view = calculate_added_node_view(
                    std::slice::from_ref(&added),
                    &MeshNetwork::new(),
                    viewport,
                )
                .unwrap();
                let span = short_ground_span(&view, viewport);
                assert!((4000.0..=6000.0).contains(&span), "lat={lat}, span={span}");
                zooms.push(view.zoom);
            }
            assert!(zooms[1] > zooms[0] + 2.0);
        }
    }

    #[test]
    fn nearby_markers_remain_visible_in_the_actual_map_projection() {
        for lat in [0.0_f64, 47.62, 80.0, -80.0] {
            for viewport in [egui::vec2(320.0, 240.0), egui::vec2(240.0, 320.0)] {
                let added = node(1, lat, 10.0, 0.0);
                // A neighbor about 6.7 km away on each axis in turn.
                for (near_lat, near_lon) in [
                    (lat + 0.06, 10.0),
                    (lat, 10.0 + 0.06 / lat.to_radians().cos()),
                ] {
                    let nearby = node(2, near_lat, near_lon, 0.0);
                    let mut mesh = MeshNetwork::new();
                    mesh.add_node(added.clone());
                    mesh.add_node(nearby.clone());
                    let view =
                        calculate_added_node_view(std::slice::from_ref(&added), &mesh, viewport)
                            .unwrap();
                    let mut memory = walkers::MapMemory::default();
                    memory.center_at(view.center);
                    memory.set_zoom(view.zoom).unwrap();
                    let rect = egui::Rect::from_min_size(egui::pos2(200.0, 100.0), viewport);
                    let projector = walkers::Projector::new(rect, &memory, view.center);
                    let site_screen = projector
                        .project(Position::new(added.lon, added.lat))
                        .to_pos2();
                    let nearby_screen = projector
                        .project(Position::new(nearby.lon, nearby.lat))
                        .to_pos2();
                    assert!(site_screen.distance(rect.center()) < 0.01);
                    assert!(
                        rect.shrink(10.0).contains(nearby_screen),
                        "lat={lat}, viewport={viewport:?}, nearby={nearby_screen:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn accepted_polar_sites_are_centered_at_their_actual_coordinates() {
        let viewport = egui::vec2(1000.0, 600.0);
        for lat in [86.0, -86.0, 89.9, -89.9, 90.0, -90.0] {
            let added = node(1, lat, 0.0, 100.0);
            let view = calculate_added_node_view(&[added], &MeshNetwork::new(), viewport).unwrap();
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, viewport);
            let mut memory = walkers::MapMemory::default();
            memory.center_at(view.center);
            memory.set_zoom(view.zoom).unwrap();
            let projector = walkers::Projector::new(rect, &memory, view.center);
            let site_screen = projector.project(Position::new(0.0, lat)).to_pos2();
            assert!(
                site_screen.distance(rect.center()) < 0.01,
                "lat={lat}, site={site_screen:?}"
            );
        }
    }

    #[test]
    fn polar_batch_positions_are_visible_in_the_actual_map_projection() {
        let viewport = egui::vec2(1000.0, 600.0);
        for sign in [-1.0, 1.0] {
            let nodes = [
                node(1, sign * 86.0, 0.0, 0.0),
                node(2, sign * 86.05, 0.02, 0.0),
            ];
            let view = calculate_added_node_view(&nodes, &MeshNetwork::new(), viewport).unwrap();
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, viewport);
            let mut memory = walkers::MapMemory::default();
            memory.center_at(view.center);
            memory.set_zoom(view.zoom).unwrap();
            let projector = walkers::Projector::new(rect, &memory, view.center);
            for added in nodes {
                let screen = projector
                    .project(Position::new(added.lon, added.lat))
                    .to_pos2();
                assert!(rect.shrink(10.0).contains(screen), "site={screen:?}");
            }
        }
    }

    #[test]
    fn batch_fits_positions_and_retains_context_for_colocated_nodes() {
        let viewport = egui::vec2(1000.0, 600.0);
        let mesh = MeshNetwork::new();
        let nodes = [
            node(1, 0.0, -0.15, 500_000.0),
            node(2, 0.0, 0.15, 500_000.0),
        ];
        let view = calculate_added_node_view(&nodes, &mesh, viewport).unwrap();
        assert!(short_ground_span(&view, viewport) < 30_000.0);
        for added in &nodes {
            let screen_offset =
                (added.lon - view.center.x()).abs() / 360.0 * 256.0 * 2.0_f64.powf(view.zoom);
            assert!(screen_offset <= f64::from(viewport.x) * 0.4 + 1e-6);
        }
        let colocated = [node(1, 47.62, -122.35, 0.0), node(2, 47.62, -122.35, 0.0)];
        let view = calculate_added_node_view(&colocated, &mesh, viewport).unwrap();
        assert!((4000.0..=6000.0).contains(&short_ground_span(&view, viewport)));
    }

    #[test]
    fn empty_or_invalid_coordinates_do_not_move_the_map() {
        let mesh = MeshNetwork::new();
        let viewport = egui::vec2(1000.0, 600.0);
        assert!(calculate_added_node_view(&[], &mesh, viewport).is_none());
        assert!(
            calculate_added_node_view(&[node(1, f64::NAN, 0.0, 0.0)], &mesh, viewport).is_none()
        );
        assert!(
            calculate_added_node_view(&[node(1, 0.0, f64::INFINITY, 0.0)], &mesh, viewport)
                .is_none()
        );
    }
}
