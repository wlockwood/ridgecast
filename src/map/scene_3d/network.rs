//! Network geometry and picking against the same terrain triangles as the 3D scene.

use egui::{Pos2, Rect};
use std::{collections::HashMap, sync::Arc};

use crate::graph::models::{HeightReference, NodeId, ResolvedNodeProfile};

use super::camera::{SceneFrame, SceneRay};
use super::render::{SceneMesh, SceneVertex};

pub(crate) type World = [f64; 3];

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(crate) enum SceneTarget {
    Node(NodeId),
    Link { source: NodeId, target: NodeId },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum HeightEvidence {
    MeasuredGround,
    AssumedOcean,
    CachedSurface,
    LandCover,
    Unavailable,
}

impl HeightEvidence {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::MeasuredGround => "Mount height above sampled bare earth",
            Self::AssumedOcean => "Mount height above assumed sea level",
            Self::CachedSurface => "Mount height above a point estimate from cached LiDAR",
            Self::LandCover => "Mount height above the modeled land-cover surface",
            Self::Unavailable => "Antenna elevation unavailable",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct AntennaElevations {
    pub ground: f64,
    pub mount: f64,
    pub antenna: f64,
    pub evidence: HeightEvidence,
}

pub(crate) fn antenna_elevations(
    node: &ResolvedNodeProfile,
    ground: (f64, HeightEvidence),
    obstruction: Option<(f64, HeightEvidence)>,
) -> Option<AntennaElevations> {
    let (surface, evidence) = match node.antenna_height_reference {
        HeightReference::Ground => (0.0, ground.1),
        HeightReference::Surface => obstruction?,
    };
    let mount = ground.0 + surface.max(0.0);
    let antenna = ground.0 + node.height_agl_over(surface);
    [ground.0, surface, mount, antenna]
        .iter()
        .all(|height| height.is_finite())
        .then_some(AntennaElevations {
            ground: ground.0,
            mount,
            antenna,
            evidence,
        })
}

#[derive(Clone, Copy)]
struct Endpoint {
    depth: f64,
    screen: Pos2,
}

const STROKE_FACES: [[usize; 3]; 2] = [[0, 1, 2], [2, 1, 3]];

struct PickQuad {
    vertices: [Endpoint; 4],
    screen_bounds: Rect,
    target: SceneTarget,
}

pub(crate) struct StrokeGeometry {
    origin: World,
    vertices: Vec<SceneVertex>,
    indices: Vec<u32>,
    picks: Vec<PickQuad>,
    pick_ids: HashMap<SceneTarget, u32>,
    pick_targets: Vec<SceneTarget>,
}

impl StrokeGeometry {
    pub(crate) fn new(frame: &SceneFrame) -> Self {
        Self {
            origin: frame.eye(),
            vertices: Vec::new(),
            indices: Vec::new(),
            picks: Vec::new(),
            pick_ids: HashMap::new(),
            pick_targets: Vec::new(),
        }
    }

    fn pick_id(&mut self, target: Option<SceneTarget>) -> u32 {
        target.map_or(0, |target| {
            *self.pick_ids.entry(target).or_insert_with(|| {
                self.pick_targets.push(target);
                self.pick_targets.len() as u32
            })
        })
    }

    pub(crate) fn add(
        &mut self,
        frame: &SceneFrame,
        world: [World; 2],
        stroke: egui::Stroke,
        target: Option<SceneTarget>,
    ) {
        let Some(ends) = frame.clip_segment(world) else {
            return;
        };
        self.segment(
            frame,
            ends.map(|(screen, depth)| Endpoint { screen, depth }),
            stroke,
            None,
            target,
        );
    }

    pub(crate) fn add_link(
        &mut self,
        frame: &SceneFrame,
        world: [World; 2],
        radii: [f32; 2],
        [outline, line]: [egui::Stroke; 2],
        target: SceneTarget,
    ) {
        let Some([(a, za), (b, zb)]) = frame.clip_segment(world) else {
            return;
        };
        let radius = |i: usize| {
            if frame.project(world[i]).is_some() {
                radii[i]
            } else {
                0.0
            }
        };
        let Some(geom) = crate::map::links::directional_link_geometry(
            a,
            b,
            radius(0),
            radius(1),
            frame.rect,
            None,
        ) else {
            return;
        };
        // The screen-space offset and marker clearance must preserve the
        // antenna line's perspective depth for both terrain and picking.
        let delta = b - a;
        let endpoint = |screen: Pos2| {
            let t = f64::from(((screen - a).dot(delta) / delta.length_sq()).clamp(0.0, 1.0));
            Endpoint {
                screen,
                depth: ((1.0 - t) / za + t / zb).recip(),
            }
        };
        self.segment(
            frame,
            [geom.start, geom.end].map(endpoint),
            line,
            Some((outline, false)),
            Some(target),
        );
        self.segment(
            frame,
            [geom.whisker_start, geom.whisker_end].map(endpoint),
            line,
            Some((outline, true)),
            Some(target),
        );
    }

    fn segment(
        &mut self,
        frame: &SceneFrame,
        [start, end]: [Endpoint; 2],
        line: egui::Stroke,
        outline: Option<(egui::Stroke, bool)>,
        target: Option<SceneTarget>,
    ) {
        let delta = end.screen - start.screen;
        if delta.length_sq() < 0.25 {
            return;
        }
        let along = delta.normalized();
        let across = along.rot90();
        let pick_id = self.pick_id(target);
        let scale = frame.pixels_per_point();
        let half_width = outline.map_or(line.width, |(stroke, _)| stroke.width) * 0.5;
        let half_length = delta.length() * 0.5;
        let color = line.color.to_srgba_unmultiplied();
        let stroke = [
            (line.width * 0.5 * scale * 256.0).round().max(1.0) as u16,
            outline.map_or(0, |(stroke, whisker)| {
                u16::from(stroke.color.a()) | (u16::from(whisker) << 8)
            }),
        ];
        let corners = [
            (start, -1.0, -1.0),
            (start, -1.0, 1.0),
            (end, 1.0, -1.0),
            (end, 1.0, 1.0),
        ];
        // Extending the ends must not change the perspective depth at the
        // unpadded hit triangles, especially when looking along a long link.
        let slope = (end.depth.recip() - start.depth.recip()) / f64::from(delta.length());
        let quad = |pad: f32| {
            corners.map(|(endpoint, x, y)| {
                let screen =
                    endpoint.screen + along * (x * pad) + across * (y * (half_width + pad));
                let depth = (endpoint.depth.recip() + f64::from(x * pad) * slope).recip();
                let depth = if depth.is_finite() && depth > 0.0 {
                    depth
                } else {
                    endpoint.depth
                };
                Endpoint { screen, depth }
            })
        };
        // A single quad covers the fill, dark outline and half-pixel fringe.
        // Keep hit triangles at the nominal edges, as in the GPU pick pass.
        let offset = self.vertices.len() as u32;
        let vertices = quad(0.5 / scale);
        for (vertex, (_, x, y)) in vertices.into_iter().zip(corners) {
            let world = frame.world_at_depth(vertex.screen, vertex.depth);
            self.vertices.push(SceneVertex {
                position: std::array::from_fn(|axis| (world[axis] - self.origin[axis]) as f32),
                color,
                uv: [
                    x * (half_length * scale + 0.5),
                    y * (half_width * scale + 0.5),
                ],
                pick_id,
                stroke,
            });
        }
        if let Some(target) = target {
            // Unproject the nominal pick quad only if a pointer enters its
            // screen bounds. Most rebuilt strokes are never hit-tested.
            let vertices = quad(0.0);
            self.picks.push(PickQuad {
                vertices,
                screen_bounds: Rect::from_points(&vertices.map(|vertex| vertex.screen)),
                target,
            });
        }
        for face in STROKE_FACES {
            self.indices.extend(face.map(|index| offset + index as u32));
        }
    }
    pub(crate) fn finish(self) -> (Option<SceneMesh>, StrokePicks, Arc<[SceneTarget]>) {
        let mesh = (!self.indices.is_empty()).then(|| SceneMesh {
            origin: self.origin,
            vertices: self.vertices.into(),
            indices: self.indices.into(),
            index_range: None,
            reference_surface: false,
            base: None,
            base_uv_transform: SceneMesh::IDENTITY_UV,
            overlay: None,
            obstruction: None,
            overlay_opacity: 0.0,
            overlay_multiply: false,
        });
        (mesh, StrokePicks(self.picks), self.pick_targets.into())
    }
}

#[derive(Default)]
pub(crate) struct StrokePicks(Vec<PickQuad>);

impl StrokePicks {
    pub(crate) fn pick(
        &self,
        frame: &SceneFrame,
        screen: Pos2,
        terrain_distance: impl FnOnce(SceneRay) -> Option<f64>,
    ) -> Option<SceneTarget> {
        let ray = frame.ray(screen)?;
        let mut hits = self.0.iter().filter_map(|quad| {
            if !quad.screen_bounds.contains(screen) {
                return None;
            }
            let world = quad
                .vertices
                .map(|vertex| frame.world_at_depth(vertex.screen, vertex.depth));
            let distance = STROKE_FACES
                .into_iter()
                .filter_map(|face| triangle_distance(ray, face.map(|index| world[index])))
                .min_by(f64::total_cmp)?;
            Some((quad.target, distance))
        });
        let first = hits.next()?;
        let mut depth = terrain_distance(ray).unwrap_or(ray.max_distance_m);
        let mut target = None;
        for (candidate, distance) in std::iter::once(first).chain(hits) {
            if distance <= depth + 1.0e-4 {
                target = Some(candidate);
                depth = distance;
            }
        }
        target
    }
}

pub(crate) fn distance_along(ray: SceneRay, world: World) -> f64 {
    dot(sub(world, ray.origin), ray.direction)
}

fn triangle_distance(ray: SceneRay, [a, b, c]: [World; 3]) -> Option<f64> {
    let ab = sub(b, a);
    let ac = sub(c, a);
    let p = cross(ray.direction, ac);
    let determinant = dot(ab, p);
    if determinant.abs() < 1.0e-12 {
        return None;
    }
    let from_a = sub(ray.origin, a);
    let u = dot(from_a, p) / determinant;
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = cross(from_a, ab);
    let v = dot(ray.direction, q) / determinant;
    if !(0.0..=1.0 - u).contains(&v) {
        return None;
    }
    let distance = dot(ac, q) / determinant;
    (0.0..=ray.max_distance_m)
        .contains(&distance)
        .then_some(distance)
}

fn sub(a: World, b: World) -> World {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: World, b: World) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: World, b: World) -> World {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, Vec2};

    #[test]
    fn antenna_uses_inherited_height_and_explicit_surface_evidence() {
        use crate::graph::models::{NodeProfile, SystemProfile};
        let system = SystemProfile {
            antenna_height_agl: 6.0,
            ..Default::default()
        };
        let node = NodeProfile {
            antenna_height_reference: Some(HeightReference::Surface),
            ..Default::default()
        }
        .resolve(Some(&system));
        let ground = (0.0, HeightEvidence::MeasuredGround);
        assert!(antenna_elevations(&node, ground, None).is_none());
        let antenna =
            antenna_elevations(&node, ground, Some((12.0, HeightEvidence::CachedSurface))).unwrap();
        assert_eq!(
            (antenna.ground, antenna.mount, antenna.antenna),
            (0.0, 12.0, 18.0)
        );
        assert_eq!(antenna.evidence, HeightEvidence::CachedSurface);
    }

    #[test]
    fn a_stroke_cannot_be_picked_through_nearer_terrain() {
        use crate::engine::terrain::GeoPoint;
        use crate::map::scene_3d::camera::{SceneCamera, ViewAnchor};
        let mut camera = SceneCamera::new(ViewAnchor {
            center: GeoPoint {
                lat: 47.0,
                lon: -122.0,
            },
            zoom: 14.0,
        });
        camera.relief_factor = 2.4;
        let viewport = Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 240.0));
        let frame = camera.frame(viewport, 1.0, [320, 240], 0).unwrap();
        let center = viewport.center();
        let target = SceneTarget::Link {
            source: 2,
            target: 9,
        };
        let mut geometry = StrokeGeometry::new(&frame);
        geometry.add(
            &frame,
            [-20.0, 20.0].map(|x| frame.world_at_depth(center + Vec2::new(x, 0.0), 100.0)),
            egui::Stroke::new(2.0, Color32::BLUE),
            Some(target),
        );
        let (_, picks, _) = geometry.finish();
        let distance = distance_along(
            frame.ray(center).unwrap(),
            frame.world_at_depth(center, 100.0),
        );
        assert_eq!(picks.pick(&frame, center, |_| Some(distance - 1.0)), None);
        assert_eq!(
            picks.pick(&frame, center, |_| Some(distance + 1.0)),
            Some(target)
        );
        assert_eq!(
            picks.pick(&frame, center + Vec2::new(0.0, 4.0), |_| panic!(
                "no stroke needs a terrain hit"
            )),
            None
        );
    }

    #[test]
    fn zoomed_out_links_remain_pickable_in_the_gap_between_markers() {
        use crate::engine::terrain::GeoPoint;
        use crate::map::scene_3d::camera::{SceneCamera, ViewAnchor};
        let camera = SceneCamera::new(ViewAnchor {
            center: GeoPoint { lat: 0.0, lon: 0.0 },
            zoom: 7.0,
        });
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        let frame = camera.frame(rect, 1.0, [800, 600], 0).unwrap();
        let ends = [391.0, 409.0].map(|x| frame.world_at_depth(Pos2::new(x, 300.0), 450_000.0));
        let target = SceneTarget::Link {
            source: 1,
            target: 2,
        };
        let mut geometry = StrokeGeometry::new(&frame);
        geometry.add_link(
            &frame,
            ends,
            [7.0; 2],
            [
                egui::Stroke::new(4.0, Color32::BLACK),
                egui::Stroke::new(2.0, Color32::BLUE),
            ],
            target,
        );
        let (_, picks, _) = geometry.finish();
        let point = Pos2::new(400.0, 303.0);
        assert_eq!(picks.pick(&frame, point, |_| None), Some(target));
        assert_eq!(picks.pick(&frame, point, |_| Some(440_000.0)), None);
    }

    #[test]
    fn clipped_directed_stroke_shares_quad_vertices_and_keeps_one_pick_id() {
        use crate::engine::terrain::GeoPoint;
        use crate::map::scene_3d::camera::{SceneCamera, ViewAnchor};

        let camera = SceneCamera::new(ViewAnchor {
            center: GeoPoint {
                lat: 47.6,
                lon: -122.3,
            },
            zoom: 14.0,
        });
        let viewport = Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 240.0));
        let frame = camera.frame(viewport, 1.0, [320, 240], 0).unwrap();
        let left = frame.world_at_depth(Pos2::new(-20.0, 120.0), 500.0);
        let right = frame.world_at_depth(Pos2::new(290.0, 120.0), 600.0);
        let target = SceneTarget::Link {
            source: 3,
            target: 7,
        };
        let mut geometry = StrokeGeometry::new(&frame);
        geometry.add_link(
            &frame,
            [left, right],
            [7.0, 7.0],
            [
                egui::Stroke::new(4.0, Color32::from_black_alpha(150)),
                egui::Stroke::new(2.0, Color32::BLUE),
            ],
            target,
        );
        let (mesh, picks, targets) = geometry.finish();
        let mesh = mesh.unwrap();
        assert_eq!(
            mesh.vertices.len(),
            8,
            "one quad each for shaft and whisker"
        );
        assert_eq!(mesh.indices.len(), 12);
        assert!(
            mesh.vertices
                .iter()
                .all(|vertex| vertex.stroke[0] == 256 && vertex.stroke[1] & 255 == 150)
        );
        assert!(mesh.vertices.iter().all(|vertex| vertex.pick_id == 1));
        assert_eq!(&*targets, &[target]);
        let point = Pos2::new(160.0, 123.0);
        assert_eq!(picks.pick(&frame, point, |_| None), Some(target));
        assert_eq!(picks.pick(&frame, point, |_| Some(450.0)), None);
        for point in [Pos2::new(1.0, 123.0), Pos2::new(133.0, 127.0)] {
            assert_eq!(picks.pick(&frame, point, |_| None), Some(target));
        }
        for point in [Pos2::new(160.0, 120.0), Pos2::new(287.0, 123.0)] {
            assert_eq!(picks.pick(&frame, point, |_| None), None);
        }
    }
}
