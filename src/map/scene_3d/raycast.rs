//! Compact terrain acceleration over the mesh's existing spatially ordered faces.

use super::camera::SceneRay;

const LEAF_FACES: usize = 8;
const BOUNDS_PADDING_M: f64 = 0.001;

type Point = [f64; 3];
type Position = [f32; 3];

#[derive(Clone, Copy)]
pub(super) struct TerrainRay {
    origin: Point,
    direction: Point,
    reciprocal: [Option<f64>; 3],
}

impl TerrainRay {
    pub(super) fn new(ray: SceneRay) -> Self {
        Self {
            origin: ray.origin,
            direction: ray.direction,
            reciprocal: ray
                .direction
                .map(|axis| (axis.abs() >= 1e-15).then(|| axis.recip())),
        }
    }

    fn relative_to(self, origin: Point) -> Self {
        Self {
            origin: subtract(self.origin, origin),
            ..self
        }
    }
}

#[derive(Clone, Copy)]
struct Bounds {
    min: Position,
    max: Position,
}

impl Bounds {
    fn empty() -> Self {
        Self {
            min: [f32::INFINITY; 3],
            max: [f32::NEG_INFINITY; 3],
        }
    }

    fn include(&mut self, point: Position) {
        for (axis, position) in point.into_iter().enumerate() {
            self.min[axis] = self.min[axis].min(position);
            self.max[axis] = self.max[axis].max(position);
        }
    }

    fn union(mut self, other: Self) -> Self {
        self.include(other.min);
        self.include(other.max);
        self
    }

    fn entry(self, ray: &TerrainRay, mut far: f64) -> Option<f64> {
        let mut near: f64 = 0.0;
        for axis in 0..3 {
            let start = f64::from(self.min[axis]) - ray.origin[axis] - BOUNDS_PADDING_M;
            let end = f64::from(self.max[axis]) - ray.origin[axis] + BOUNDS_PADDING_M;
            if let Some(reciprocal) = ray.reciprocal[axis] {
                let a = start * reciprocal;
                let b = end * reciprocal;
                near = near.max(a.min(b));
                far = far.min(a.max(b));
                if near > far {
                    return None;
                }
            } else if start > 0.0 || end < 0.0 {
                return None;
            }
        }
        Some(near)
    }
}

enum NodeKind {
    Leaf(std::ops::Range<usize>),
    Branch([usize; 2]),
}

struct Node {
    bounds: Bounds,
    kind: NodeKind,
}

pub(super) struct TerrainRayIndex {
    nodes: Vec<Node>,
    faces: Box<[[u32; 3]]>,
}

pub(super) struct IndexedHit {
    pub(super) face: [usize; 3],
    pub(super) distance_m: f64,
    pub(super) barycentric: [f64; 3],
    ordinal: usize,
}

impl TerrainRayIndex {
    pub(super) fn build(indices: &[u32], position: impl Fn(usize) -> Position) -> Self {
        let faces: Box<[[u32; 3]]> = indices.as_chunks::<3>().0.into();
        let mut nodes = Vec::new();
        if !faces.is_empty() {
            nodes.reserve(faces.len().div_ceil(LEAF_FACES).next_power_of_two() * 2 - 1);
            Self::build_node(&mut nodes, &faces, 0, &position);
        }
        Self { nodes, faces }
    }

    fn build_node(
        nodes: &mut Vec<Node>,
        faces: &[[u32; 3]],
        first: usize,
        position: &impl Fn(usize) -> Position,
    ) -> usize {
        let (bounds, kind) = if faces.len() <= LEAF_FACES {
            let mut bounds = Bounds::empty();
            for &index in faces.iter().flatten() {
                bounds.include(position(index as usize));
            }
            (bounds, NodeKind::Leaf(first..first + faces.len()))
        } else {
            // Mesh faces are already ordered by spatial subdivision. Filtering missing faces
            // preserves that order, so splits can reuse it without sorting each terrain tile.
            let middle = faces.len() / 2;
            let (left, right) = faces.split_at(middle);
            let left = Self::build_node(nodes, left, first, position);
            let right = Self::build_node(nodes, right, first + middle, position);
            (
                nodes[left].bounds.union(nodes[right].bounds),
                NodeKind::Branch([left, right]),
            )
        };
        let index = nodes.len();
        nodes.push(Node { bounds, kind });
        index
    }

    pub(super) fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub(super) fn hit(
        &self,
        ray: &TerrainRay,
        origin: Point,
        mut nearest: f64,
        position: impl Fn(usize) -> Position,
    ) -> Option<IndexedHit> {
        let root = self.nodes.len().checked_sub(1)?;
        let ray = ray.relative_to(origin);
        self.nodes[root].bounds.entry(&ray, nearest)?;
        let mut best = None;
        self.visit(root, &ray, &mut nearest, &mut best, &position);
        best
    }

    fn visit(
        &self,
        node: usize,
        ray: &TerrainRay,
        nearest: &mut f64,
        best: &mut Option<IndexedHit>,
        position: &impl Fn(usize) -> Position,
    ) {
        match &self.nodes[node].kind {
            NodeKind::Leaf(faces) => {
                for ordinal in faces.clone() {
                    let face = self.faces[ordinal].map(|index| index as usize);
                    let [a, b, c] = face.map(|index| position(index).map(f64::from));
                    let Some((distance_m, barycentric)) = intersect_triangle(ray, a, b, c) else {
                        continue;
                    };
                    if distance_m <= *nearest
                        && (distance_m < *nearest
                            || best.as_ref().is_none_or(|hit| ordinal > hit.ordinal))
                    {
                        *nearest = distance_m;
                        *best = Some(IndexedHit {
                            face,
                            distance_m,
                            barycentric,
                            ordinal,
                        });
                    }
                }
            }
            NodeKind::Branch([a, b]) => {
                let a_near = self.nodes[*a].bounds.entry(ray, *nearest);
                let b_near = self.nodes[*b].bounds.entry(ray, *nearest);
                let (first, first_near, second, second_near) =
                    if a_near.unwrap_or(f64::INFINITY) <= b_near.unwrap_or(f64::INFINITY) {
                        (*a, a_near, *b, b_near)
                    } else {
                        (*b, b_near, *a, a_near)
                    };
                if first_near.is_some() {
                    self.visit(first, ray, nearest, best, position);
                }
                if second_near.is_some_and(|entry| entry <= *nearest) {
                    self.visit(second, ray, nearest, best, position);
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn candidate_count(
        &self,
        ray: &TerrainRay,
        origin: Point,
        max_distance: f64,
    ) -> usize {
        let ray = ray.relative_to(origin);
        self.nodes
            .iter()
            .filter_map(|node| match &node.kind {
                NodeKind::Leaf(faces) if node.bounds.entry(&ray, max_distance).is_some() => {
                    Some(faces.len())
                }
                _ => None,
            })
            .sum()
    }
}

fn subtract(a: Point, b: Point) -> Point {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: Point, b: Point) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: Point, b: Point) -> Point {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn intersect_triangle(ray: &TerrainRay, a: Point, b: Point, c: Point) -> Option<(f64, Point)> {
    let ab = subtract(b, a);
    let ac = subtract(c, a);
    let p = cross(ray.direction, ac);
    let det = dot(ab, p);
    if det.abs() < 1e-12 {
        return None;
    }
    let translation = subtract(ray.origin, a);
    let u = dot(translation, p) / det;
    if !(-1e-9..=1.0 + 2e-9).contains(&u) {
        return None;
    }
    let q = cross(translation, ab);
    let v = dot(ray.direction, q) / det;
    if v < -1e-9 || u + v > 1.0 + 1e-9 {
        return None;
    }
    let t = dot(ac, q) / det;
    (t > 0.0).then_some((t, [1.0 - u - v, u, v]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_ray_keeps_the_nearest_face_and_obeys_the_distance_limit() {
        let mut vertices = Vec::new();
        for z in [0.0, 55.0, 35.0, 15.0, 80.0, 30.0, 20.0, 50.0, 75.0, 65.0] {
            vertices.extend([[0.0, 0.0, z], [10.0, 0.0, z], [0.0, 10.0, z]]);
        }
        let indices: Vec<_> = (0..vertices.len() as u32).collect();
        let position = |i| vertices[i];
        let index = TerrainRayIndex::build(&indices, position);
        let world_origin = [-2_161_007.25, 1_247_658.0, 3_321_711.0];
        let ray = TerrainRay::new(SceneRay {
            origin: [
                world_origin[0] + 2.0,
                world_origin[1] + 3.0,
                world_origin[2] + 100.0,
            ],
            direction: [0.0, 0.0, -1.0],
            max_distance_m: 100.0,
        });
        let hit = index.hit(&ray, world_origin, 100.0, position).unwrap();
        assert_eq!(hit.face, [12, 13, 14]);
        assert_eq!(hit.distance_m, 20.0);
        assert!(
            hit.barycentric
                .into_iter()
                .zip([0.5, 0.2, 0.3])
                .all(|(actual, expected)| (actual - expected).abs() < 1e-12)
        );
        assert!(index.hit(&ray, world_origin, 19.0, position).is_none());
        let shifted_origin = [world_origin[0] + 11.0, world_origin[1], world_origin[2]];
        assert!(index.hit(&ray, shifted_origin, 100.0, position).is_none());
    }
}
