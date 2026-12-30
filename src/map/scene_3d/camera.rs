//! Geographic camera and the shared render and pointer projection.

use egui::{Pos2, Rect, epaint::ViewportInPixels};

use crate::engine::terrain::GeoPoint;

const SEMI_MAJOR_M: f64 = 6_378_137.0;
const FLATTENING: f64 = 1.0 / 298.257_223_563;
const SEMI_MINOR_M: f64 = SEMI_MAJOR_M * (1.0 - FLATTENING);
const ECCENTRICITY_SQUARED: f64 = FLATTENING * (2.0 - FLATTENING);
const WORLD_WIDTH_M: f64 = std::f64::consts::TAU * SEMI_MAJOR_M;
const HALF_VERTICAL_FOV: f64 = std::f64::consts::PI / 6.0;
pub(crate) const MIN_ZOOM: f64 = 5.0;
pub(crate) const MAX_ZOOM: f64 = 19.0;
pub(crate) const MAX_CAMERA_DISTANCE_M: f64 = 720_000.0;
pub(crate) const MAX_RENDER_DEPTH_M: f64 = 2_000_000.0;
pub(crate) const MAX_MERCATOR_LATITUDE: f64 = 85.051_128_779_806_6;
pub(crate) const DEFAULT_TILT_DEG: f64 = 45.0;
pub(crate) const MAX_TILT_DEG: f64 = 70.0;

type World = [f64; 3];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Relief {
    #[default]
    TrueScale,
    OneAndHalf,
    Double,
    Triple,
}

impl Relief {
    pub const ALL: [Self; 4] = [
        Self::TrueScale,
        Self::OneAndHalf,
        Self::Double,
        Self::Triple,
    ];

    pub fn factor(self) -> f64 {
        match self {
            Self::TrueScale => 1.0,
            Self::OneAndHalf => 1.5,
            Self::Double => 2.0,
            Self::Triple => 3.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ViewAnchor {
    pub center: GeoPoint,
    pub zoom: f64,
}

impl ViewAnchor {
    /// Walkers uses 256 logical points per tile, independent of display scale.
    pub fn metres_per_point(self) -> f64 {
        WORLD_WIDTH_M * self.center.lat.to_radians().cos() / (256.0 * self.zoom.exp2())
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SceneCamera {
    pub anchor: ViewAnchor,
    /// Clockwise from geographic north.
    pub bearing_deg: f64,
    /// 0° faces straight down.
    pub tilt_deg: f64,
    pub relief_factor: f64,
    pub target_elevation_m: f64,
    /// A ready terrain sample at the eye, including the desired clearance.
    pub minimum_eye_elevation_m: Option<f64>,
}

impl SceneCamera {
    pub fn new(anchor: ViewAnchor) -> Self {
        Self {
            anchor,
            bearing_deg: 0.0,
            tilt_deg: DEFAULT_TILT_DEG,
            relief_factor: 1.0,
            target_elevation_m: 0.0,
            minimum_eye_elevation_m: None,
        }
    }

    pub fn frame(
        &self,
        rect: Rect,
        pixels_per_point: f32,
        screen_size_px: [u32; 2],
        generation: u64,
    ) -> Option<SceneFrame> {
        if !(pixels_per_point.is_finite() && pixels_per_point > 0.0 && rect.is_finite()) {
            return None;
        }
        let viewport = ViewportInPixels::from_points(&rect, pixels_per_point, screen_size_px);
        let physical_size = [viewport.width_px as u32, viewport.height_px as u32];
        if physical_size.contains(&0) {
            return None;
        }

        let mut anchor = self.anchor;
        if !(anchor.center.lat.is_finite()
            && anchor.center.lon.is_finite()
            && anchor.zoom.is_finite()
            && self.target_elevation_m.is_finite()
            && self.bearing_deg.is_finite()
            && self.tilt_deg.is_finite())
        {
            return None;
        }
        anchor.center.lat = anchor
            .center
            .lat
            .clamp(-MAX_MERCATOR_LATITUDE, MAX_MERCATOR_LATITUDE);
        anchor.center.lon = wrap_longitude(anchor.center.lon);
        let target = geo_to_world(anchor.center, self.target_elevation_m);
        let [east, north, local_up] = east_north_up(anchor.center);
        let (sin_bearing, cos_bearing) = self.bearing_deg.rem_euclid(360.0).to_radians().sin_cos();
        let heading = add(scale(north, cos_bearing), scale(east, sin_bearing));
        let right = add(scale(east, cos_bearing), scale(north, -sin_bearing));
        let (sin_tilt, cos_tilt) = self
            .tilt_deg
            .clamp(0.0, MAX_TILT_DEG)
            .to_radians()
            .sin_cos();
        let vertical_slope = HALF_VERTICAL_FOV.tan();
        let horizontal_slope =
            vertical_slope * f64::from(physical_size[0]) / f64::from(physical_size[1]);
        let height_points = f64::from(physical_size[1]) / f64::from(pixels_per_point);
        let distance = (height_points * anchor.metres_per_point() / (2.0 * vertical_slope))
            .clamp(2.0, MAX_CAMERA_DISTANCE_M);

        // Fix the target and view distance in the displayed scene. The world-space eye
        // uses the inverse scale so terrain clearance can still be checked in real metres.
        let relief = self.relief_factor;
        let mut eye = add(
            target,
            add(
                scale(heading, -distance * sin_tilt),
                scale(local_up, distance * cos_tilt / relief),
            ),
        );
        if let Some(minimum) = self.minimum_eye_elevation_m.filter(|h| h.is_finite()) {
            // Recheck once because target up and eye up differ over regional distances.
            for _ in 0..2 {
                let lift = (minimum - world_to_geo(eye).1).max(0.0);
                eye = add(eye, scale(local_up, lift));
            }
        }
        let to_target = scale_up(sub(target, eye), local_up, relief);
        let actual_distance = length(to_target);
        let forward = scale(to_target, actual_distance.recip());
        let up = cross(right, forward);
        let near = (actual_distance * 0.001).clamp(0.1, 100.0);
        let far = (actual_distance * 10.0).clamp(100.0, MAX_RENDER_DEPTH_M);
        Some(SceneFrame {
            anchor,
            rect,
            generation,
            physical_origin: [viewport.left_px as u32, viewport.top_px as u32],
            physical_size,
            pixels_per_point,
            eye,
            target_elevation_m: self.target_elevation_m,
            target_distance_m: actual_distance,
            right,
            // The stretch is symmetric, so we can apply it to the projection axes once
            // instead of transforming each point. Rays use the inverse stretch.
            up: scale_up(up, local_up, relief),
            forward: scale_up(forward, local_up, relief),
            ray_up: scale_up(up, local_up, relief.recip()),
            ray_forward: scale_up(forward, local_up, relief.recip()),
            relief_factor: relief,
            horizontal_slope,
            vertical_slope,
            near,
            far,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SceneFrame {
    pub anchor: ViewAnchor,
    pub rect: Rect,
    pub generation: u64,
    pub physical_origin: [u32; 2],
    pub physical_size: [u32; 2],
    pixels_per_point: f32,
    eye: World,
    pub(crate) target_elevation_m: f64,
    target_distance_m: f64,
    right: World,
    up: World,
    forward: World,
    ray_up: World,
    ray_forward: World,
    pub(crate) relief_factor: f64,
    horizontal_slope: f64,
    vertical_slope: f64,
    near: f64,
    far: f64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SceneRay {
    /// ECEF point on the camera's near clip plane.
    pub origin: World,
    /// Unit ECEF vector from the eye through the pointer.
    pub direction: World,
    /// Ray distance from the near plane to the far clip plane.
    pub max_distance_m: f64,
}

impl SceneFrame {
    /// Radius about the target enclosing the entire view, including the corners
    /// of a wide pane and the distant ground visible when looking toward the sky.
    pub(crate) fn view_radius_m(&self) -> f64 {
        let diagonal = self.horizontal_slope.hypot(self.vertical_slope);
        let radius = |depth: f64| (depth - self.target_distance_m).hypot(depth * diagonal);
        radius(self.near).max(radius(self.far))
    }

    pub(crate) fn minimum_zoom(&self) -> f64 {
        let height_points = f64::from(self.physical_size[1]) / f64::from(self.pixels_per_point);
        let uncapped_distance =
            height_points * self.anchor.metres_per_point() / (2.0 * self.vertical_slope);
        (self.anchor.zoom + (uncapped_distance / MAX_CAMERA_DISTANCE_M).log2())
            .clamp(MIN_ZOOM, MAX_ZOOM)
    }

    /// Keep the world point indicated by the cursor under the cursor after zooming.
    /// Where the ray is sky, use a point at the camera target's depth as the pivot.
    pub(crate) fn zoom_center(
        &self,
        cursor: Pos2,
        hit: Option<f64>,
        target_elevation_m: f64,
        mut frame_at: impl FnMut(GeoPoint) -> Option<Self>,
    ) -> GeoPoint {
        let origin = geo_to_world(self.anchor.center, target_elevation_m);
        let Some(ray) = self.ray(cursor) else {
            return self.anchor.center;
        };
        let ground = hit
            .map(|distance| add(ray.origin, scale(ray.direction, distance)))
            .or_else(|| {
                self.ground_position(cursor, target_elevation_m)
                    .map(|point| geo_to_world(point, target_elevation_m))
            });
        let pivot = ground.unwrap_or_else(|| {
            self.world_at_depth(cursor, dot(self.forward, sub(origin, self.eye)))
        });
        let [east, north, up] = east_north_up(self.anchor.center);
        let point_at = |x, y| {
            let (mut point, _) = world_to_geo(add(origin, add(scale(east, x), scale(north, y))));
            point.lat = point
                .lat
                .clamp(-MAX_MERCATOR_LATITUDE, MAX_MERCATOR_LATITUDE);
            point
        };
        let Some(first) = frame_at(self.anchor.center) else {
            return self.anchor.center;
        };
        let reference = if let Some(next_ray) = first.ray(cursor)
            && ground.is_some()
            && dot(next_ray.direction, up).abs() > 0.03
        {
            let distance = dot(sub(pivot, next_ray.origin), up) / dot(next_ray.direction, up);
            add(next_ray.origin, scale(next_ray.direction, distance))
        } else {
            first.world_at_depth(cursor, dot(first.forward, sub(origin, first.eye)))
        };
        let delta = sub(pivot, reference);
        let mut offset = [dot(delta, east), dot(delta, north)];
        for _ in 0..8 {
            let [x, y] = offset;
            let Some(frame) = frame_at(point_at(x, y)) else {
                break;
            };
            let Some(at) = frame.project_unclipped(pivot) else {
                break;
            };
            let error = cursor - at;
            if error.length_sq() < 0.01 {
                break;
            }
            let step = frame.anchor.metres_per_point().max(1.0);
            let Some(dx) = frame_at(point_at(x + step, y)).and_then(|f| f.project_unclipped(pivot))
            else {
                break;
            };
            let Some(dy) = frame_at(point_at(x, y + step)).and_then(|f| f.project_unclipped(pivot))
            else {
                break;
            };
            let dx = dx - at;
            let dy = dy - at;
            let determinant = f64::from(dx.x * dy.y - dx.y * dy.x);
            if determinant.abs() < 1e-7 {
                break;
            }
            let limit = MAX_CAMERA_DISTANCE_M * 0.5;
            offset[0] += (step * f64::from(error.x * dy.y - error.y * dy.x) / determinant)
                .clamp(-limit, limit);
            offset[1] += (step * f64::from(dx.x * error.y - dx.y * error.x) / determinant)
                .clamp(-limit, limit);
        }
        point_at(offset[0], offset[1])
    }

    pub fn eye(&self) -> World {
        self.eye
    }

    pub(crate) fn view_axes(&self) -> [World; 2] {
        [
            scale(self.ray_forward, length(self.ray_forward).recip()),
            self.right,
        ]
    }

    /// Reject a bounding sphere only if it lies entirely outside one plane.
    pub(super) fn sphere_in_view(&self, center: World, radius: f64) -> bool {
        // The stretched sphere fits in a sphere of this radius in display space.
        let radius = radius * self.relief_factor;
        let offset = sub(center, self.eye);
        let depth = dot(self.forward, offset);
        let inside = |axis, slope: f64| {
            dot(axis, offset).abs() <= depth * slope + radius * (1.0 + slope * slope).sqrt()
        };
        depth + radius >= self.near
            && depth - radius <= self.far
            && inside(self.right, self.horizontal_slope)
            && inside(self.up, self.vertical_slope)
    }

    pub fn project(&self, world: World) -> Option<Pos2> {
        let offset = sub(world, self.eye);
        let depth = dot(self.forward, offset);
        if !(self.near..=self.far).contains(&depth) {
            return None;
        }
        let x = dot(self.right, offset) / (depth * self.horizontal_slope);
        let y = dot(self.up, offset) / (depth * self.vertical_slope);
        (x.abs() <= 1.0 && y.abs() <= 1.0).then(|| self.screen_from_ndc(x, y))
    }

    pub(super) fn project_unclipped(&self, world: World) -> Option<Pos2> {
        let offset = sub(world, self.eye);
        let depth = dot(self.forward, offset);
        (depth > 0.0).then(|| {
            self.screen_from_ndc(
                dot(self.right, offset) / (depth * self.horizontal_slope),
                dot(self.up, offset) / (depth * self.vertical_slope),
            )
        })
    }

    pub(super) fn pixels_per_point(&self) -> f32 {
        self.pixels_per_point
    }

    pub fn ray(&self, screen: Pos2) -> Option<SceneRay> {
        let x = (f64::from(screen.x) * f64::from(self.pixels_per_point)
            - f64::from(self.physical_origin[0]))
            / f64::from(self.physical_size[0]);
        let y = (f64::from(screen.y) * f64::from(self.pixels_per_point)
            - f64::from(self.physical_origin[1]))
            / f64::from(self.physical_size[1]);
        // Point coordinates are f32. Allow just enough tolerance for the rounded pixel edge
        // to round-trip back through screen_from_ndc.
        let tolerance = 1e-7;
        if !((-tolerance..=1.0 + tolerance).contains(&x)
            && (-tolerance..=1.0 + tolerance).contains(&y))
        {
            return None;
        }
        Some(self.ray_from_ndc(2.0 * x.clamp(0.0, 1.0) - 1.0, 1.0 - 2.0 * y.clamp(0.0, 1.0)))
    }

    /// Fallback intersection for navigation and tile selection while local relief is absent.
    pub fn ground_position(&self, screen: Pos2, elevation_m: f64) -> Option<GeoPoint> {
        intersect_ellipsoid(self.ray(screen)?, elevation_m)
    }

    pub(super) fn terrain_elevation_range(&self) -> [f64; 3] {
        let relief = (self.target_distance_m * 0.35).clamp(20.0, 4_000.0);
        let center = self.target_elevation_m;
        [(center - relief).max(-1_000.0), center, center + relief]
    }

    /// Sample the visible ground envelope, including the far boundary when the pane sees sky.
    pub fn ground_footprint(&self, elevation_m: f64) -> Vec<GeoPoint> {
        let ellipsoid = Ellipsoid::at_elevation(elevation_m);
        let intersect = |x, y| {
            // The direction advances one metre in view depth per unit. The
            // footprint only needs a geodetic conversion for the final hit.
            let direction = self.direction_from_ndc(x, y);
            let origin = add(self.eye, scale(direction, self.near));
            ellipsoid.intersect(origin, direction, self.far - self.near)
        };
        let Some(center) = intersect(0.0, 0.0) else {
            return vec![self.anchor.center];
        };
        let mut points = Vec::with_capacity(53);
        points.push(world_to_geo(center).0);
        for step in 0..=12 {
            let across = f64::from(step) / 6.0 - 1.0;
            for (x, y) in [(across, -1.0), (across, 1.0), (-1.0, across), (1.0, across)] {
                if let Some(point) = intersect(x, y) {
                    points.push(world_to_geo(point).0);
                } else {
                    let (mut visible, mut sky, mut last_hit) = (0.0, 1.0, center);
                    for _ in 0..10 {
                        let middle = (visible + sky) * 0.5;
                        if let Some(point) = intersect(x * middle, y * middle) {
                            last_hit = point;
                            visible = middle;
                        } else {
                            sky = middle;
                        }
                    }
                    points.push(world_to_geo(last_hit).0);
                }
            }
        }
        points
    }

    pub(super) fn resized(&self, viewport: &ViewportInPixels, pixels_per_point: f32) -> bool {
        self.physical_size != [viewport.width_px as u32, viewport.height_px as u32]
            || self.physical_origin != [viewport.left_px as u32, viewport.top_px as u32]
            || self.pixels_per_point != pixels_per_point
    }

    pub(super) fn physical_pixel(&self, screen: Pos2) -> Option<[u32; 2]> {
        let relative =
            [screen.x, screen.y].map(|value| f64::from(value) * f64::from(self.pixels_per_point));
        let local = std::array::from_fn(|axis| {
            relative[axis].floor() - f64::from(self.physical_origin[axis])
        });
        local
            .iter()
            .zip(self.physical_size)
            .all(|(&coordinate, size)| (0.0..f64::from(size)).contains(&coordinate))
            .then(|| local.map(|coordinate| coordinate as u32))
    }

    /// Sample the same location as the fragment at the pointer's physical pixel.
    pub(crate) fn pixel_ray(&self, screen: Pos2) -> Option<SceneRay> {
        let [column, row] = self.physical_pixel(screen)?;
        let x = 2.0 * (f64::from(column) + 0.5) / f64::from(self.physical_size[0]) - 1.0;
        let y = 1.0 - 2.0 * (f64::from(row) + 0.5) / f64::from(self.physical_size[1]);
        Some(self.ray_from_ndc(x, y))
    }

    /// Column-major projection of ECEF offsets from the mesh's own origin. The subtraction
    /// and camera transform are computed in f64 before uploading any components to the GPU.
    pub(super) fn clip_from_mesh_origin(&self, origin: World) -> [[f32; 4]; 4] {
        let origin_from_eye = sub(origin, self.eye);
        // Reverse depth so 0 is far, and floating-point precision favors distant samples.
        let z_scale = -self.near / (self.far - self.near);
        let z_offset = self.near * self.far / (self.far - self.near);
        let component = |right: f64, up: f64, forward: f64, translation: f64| {
            [
                (right / self.horizontal_slope) as f32,
                (up / self.vertical_slope) as f32,
                (z_scale * forward + translation) as f32,
                forward as f32,
            ]
        };
        [
            component(self.right[0], self.up[0], self.forward[0], 0.0),
            component(self.right[1], self.up[1], self.forward[1], 0.0),
            component(self.right[2], self.up[2], self.forward[2], 0.0),
            component(
                dot(self.right, origin_from_eye),
                dot(self.up, origin_from_eye),
                dot(self.forward, origin_from_eye),
                z_offset,
            ),
        ]
    }

    fn screen_from_ndc(&self, x: f64, y: f64) -> Pos2 {
        let ppp = f64::from(self.pixels_per_point);
        let x = (f64::from(self.physical_origin[0])
            + (x + 1.0) * 0.5 * f64::from(self.physical_size[0]))
            / ppp;
        let y = (f64::from(self.physical_origin[1])
            + (1.0 - y) * 0.5 * f64::from(self.physical_size[1]))
            / ppp;
        egui::pos2(x as f32, y as f32)
    }

    fn direction_from_ndc(&self, x: f64, y: f64) -> World {
        // The unnormalized direction has unit depth in the camera's clip space.
        add(
            self.ray_forward,
            add(
                scale(self.right, x * self.horizontal_slope),
                scale(self.ray_up, y * self.vertical_slope),
            ),
        )
    }

    fn ray_from_ndc(&self, x: f64, y: f64) -> SceneRay {
        let direction = self.direction_from_ndc(x, y);
        let direction_length = length(direction);
        SceneRay {
            origin: add(self.eye, scale(direction, self.near)),
            direction: scale(direction, direction_length.recip()),
            max_distance_m: (self.far - self.near) * direction_length,
        }
    }
}

impl SceneFrame {
    /// Clip a filled ground ring at the depth planes before projecting it.
    /// Edges introduced by clipping close the fill mask.
    pub(crate) fn project_fill_ring(&self, ring: &[World]) -> Vec<Pos2> {
        let mut points: Vec<_> = ring
            .iter()
            .map(|&world| {
                let offset = sub(world, self.eye);
                [
                    dot(self.right, offset),
                    dot(self.up, offset),
                    dot(self.forward, offset),
                ]
            })
            .collect();
        for (depth, direction) in [(self.near, 1.0), (self.far, -1.0)] {
            let Some(mut previous) = points.last().copied() else {
                break;
            };
            let mut inside = (previous[2] - depth) * direction >= 0.0;
            let mut clipped = Vec::with_capacity(points.len());
            for point in points {
                let next_inside = (point[2] - depth) * direction >= 0.0;
                if inside != next_inside {
                    let t = (depth - previous[2]) / (point[2] - previous[2]);
                    clipped.push(add(previous, scale(sub(point, previous), t)));
                }
                if next_inside {
                    clipped.push(point);
                }
                previous = point;
                inside = next_inside;
            }
            points = clipped;
        }
        points
            .into_iter()
            .map(|[x, y, depth]| {
                self.screen_from_ndc(
                    x / (depth * self.horizontal_slope),
                    y / (depth * self.vertical_slope),
                )
            })
            .collect()
    }

    /// Clip at the same six planes as the GPU before expanding a link to screen width.
    pub(crate) fn clip_segment(&self, [start, end]: [World; 2]) -> Option<[(Pos2, f64); 2]> {
        let to_camera = |world| {
            let from_eye = sub(world, self.eye);
            [
                dot(self.right, from_eye),
                dot(self.up, from_eye),
                dot(self.forward, from_eye),
            ]
        };
        let a = to_camera(start);
        let b = to_camera(end);
        let distances = |[x, y, depth]: World| {
            let horizontal = depth * self.horizontal_slope;
            let vertical = depth * self.vertical_slope;
            [
                horizontal + x,
                horizontal - x,
                vertical + y,
                vertical - y,
                depth - self.near,
                self.far - depth,
            ]
        };
        let (mut entry, mut exit) = (0.0_f64, 1.0_f64);
        for (a, b) in distances(a).into_iter().zip(distances(b)) {
            if a < 0.0 && b < 0.0 {
                return None;
            }
            if a < 0.0 {
                entry = entry.max(a / (a - b));
            } else if b < 0.0 {
                exit = exit.min(a / (a - b));
            }
        }
        if exit < entry || ![entry, exit].iter().all(|t| t.is_finite()) {
            return None;
        }
        let endpoint = |t: f64| {
            let [x, y, depth] = add(a, scale(sub(b, a), t));
            let screen = self.screen_from_ndc(
                x / (depth * self.horizontal_slope),
                y / (depth * self.vertical_slope),
            );
            (screen, depth)
        };
        Some([endpoint(entry), endpoint(exit)])
    }

    pub(super) fn world_at_depth(&self, screen: Pos2, depth: f64) -> World {
        let pixels_per_point = f64::from(self.pixels_per_point);
        let normalized = |position, origin, size| {
            (f64::from(position) * pixels_per_point - f64::from(origin)) / f64::from(size)
        };
        let x = 2.0 * normalized(screen.x, self.physical_origin[0], self.physical_size[0]) - 1.0;
        let y = 1.0 - 2.0 * normalized(screen.y, self.physical_origin[1], self.physical_size[1]);
        add(self.eye, scale(self.direction_from_ndc(x, y), depth))
    }
}

/// WGS84 ECEF in metres, with the resolved elevation used as the visual height offset.
pub(crate) fn geo_to_world(point: GeoPoint, elevation_m: f64) -> World {
    LatitudeBand::new(point.lat).world(longitude_axes(point.lon), elevation_m)
}

/// The WGS84 prime vertical and geodetic latitude are shared by every
/// vertex on a Web Mercator row, independent of the applied surface height.
#[derive(Clone, Copy)]
pub(super) struct LatitudeBand {
    sin_lat: f64,
    cos_lat: f64,
    prime_vertical: f64,
}
pub(super) fn longitude_axes(lon: f64) -> (f64, f64) {
    wrap_longitude(lon).to_radians().sin_cos()
}
impl LatitudeBand {
    pub(super) fn new(lat: f64) -> Self {
        let (sin_lat, cos_lat) = lat.to_radians().sin_cos();
        let prime_vertical = SEMI_MAJOR_M / (1.0 - ECCENTRICITY_SQUARED * sin_lat * sin_lat).sqrt();
        Self {
            sin_lat,
            cos_lat,
            prime_vertical,
        }
    }
    pub(super) fn world(self, (sin_lon, cos_lon): (f64, f64), elevation_m: f64) -> World {
        let Self {
            sin_lat,
            cos_lat,
            prime_vertical,
        } = self;
        let equatorial = (prime_vertical + elevation_m) * cos_lat;
        [
            equatorial * cos_lon,
            equatorial * sin_lon,
            (prime_vertical * (1.0 - ECCENTRICITY_SQUARED) + elevation_m) * sin_lat,
        ]
    }
}

pub(crate) fn world_to_geo([x, y, z]: World) -> (GeoPoint, f64) {
    let radius = x.hypot(y);
    let lon = wrap_longitude(y.atan2(x).to_degrees());
    let mut lat = z.atan2(radius * (1.0 - ECCENTRICITY_SQUARED));
    for _ in 0..5 {
        let sine = lat.sin();
        let prime_vertical = SEMI_MAJOR_M / (1.0 - ECCENTRICITY_SQUARED * sine * sine).sqrt();
        lat = (z + ECCENTRICITY_SQUARED * prime_vertical * sine).atan2(radius);
    }
    let (sine, cosine) = lat.sin_cos();
    let height = radius * cosine + z * sine
        - SEMI_MAJOR_M * (1.0 - ECCENTRICITY_SQUARED * sine * sine).sqrt();
    (
        GeoPoint {
            lat: lat.to_degrees(),
            lon,
        },
        height,
    )
}

pub(super) fn wrap_longitude(lon: f64) -> f64 {
    (lon + 180.0).rem_euclid(360.0) - 180.0
}

pub(super) fn east_north_up(point: GeoPoint) -> [World; 3] {
    let (sin_lat, cos_lat) = point.lat.to_radians().sin_cos();
    let (sin_lon, cos_lon) = point.lon.to_radians().sin_cos();
    [
        [-sin_lon, cos_lon, 0.0],
        [-sin_lat * cos_lon, -sin_lat * sin_lon, cos_lat],
        [cos_lat * cos_lon, cos_lat * sin_lon, sin_lat],
    ]
}

fn intersect_ellipsoid(ray: SceneRay, elevation_m: f64) -> Option<GeoPoint> {
    Ellipsoid::at_elevation(elevation_m)
        .intersect(ray.origin, ray.direction, ray.max_distance_m)
        .map(|world| world_to_geo(world).0)
}

struct Ellipsoid {
    equatorial_scale: f64,
    polar_scale: f64,
}

impl Ellipsoid {
    fn at_elevation(elevation_m: f64) -> Self {
        Self {
            equatorial_scale: (SEMI_MAJOR_M + elevation_m).recip(),
            polar_scale: (SEMI_MINOR_M + elevation_m).recip(),
        }
    }

    fn intersect(&self, origin: World, direction: World, limit: f64) -> Option<World> {
        let to_unit_sphere = |v: World| {
            [
                v[0] * self.equatorial_scale,
                v[1] * self.equatorial_scale,
                v[2] * self.polar_scale,
            ]
        };
        let scaled_origin = to_unit_sphere(origin);
        let scaled_direction = to_unit_sphere(direction);
        let quadratic = dot(scaled_direction, scaled_direction);
        let projection = dot(scaled_origin, scaled_direction);
        let offset = dot(scaled_origin, scaled_origin) - 1.0;
        let discriminant = projection * projection - quadratic * offset;
        if discriminant < 0.0 {
            return None;
        }
        let root = discriminant.sqrt();
        let near = (-projection - root) / quadratic;
        let distance = if near >= 0.0 {
            near
        } else {
            (-projection + root) / quadratic
        };
        (0.0..=limit)
            .contains(&distance)
            .then(|| add(origin, scale(direction, distance)))
    }
}

fn dot(a: World, b: World) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn scale_up(vector: World, up: World, factor: f64) -> World {
    add(vector, scale(up, dot(vector, up) * (factor - 1.0)))
}

pub(super) fn cross(a: World, b: World) -> World {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub(super) fn length(v: World) -> f64 {
    dot(v, v).sqrt()
}

pub(super) fn scale(v: World, factor: f64) -> World {
    v.map(|x| x * factor)
}

pub(super) fn add(a: World, b: World) -> World {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

pub(super) fn sub(a: World, b: World) -> World {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX_SCREEN: [u32; 2] = [2048, 2048];

    fn camera_at(lat: f64, lon: f64, zoom: f64) -> SceneCamera {
        SceneCamera::new(ViewAnchor {
            center: GeoPoint { lat, lon },
            zoom,
        })
    }

    fn rect() -> Rect {
        Rect::from_min_max(egui::pos2(100.25, 30.375), egui::pos2(200.5, 160.625))
    }

    #[test]
    fn relief_stretches_height_for_rendering_and_unprojects_to_real_metres() {
        let mut camera = camera_at(48.1, -122.2, 14.0);
        camera.bearing_deg = 72.0;
        camera.target_elevation_m = 340.0;
        let target = geo_to_world(camera.anchor.center, camera.target_elevation_m);
        let [east, _, up] = east_north_up(camera.anchor.center);
        let origin = add(target, scale(east, 100.0));
        let point = add(origin, scale(up, 50.0));
        let reference = camera.frame(rect(), 1.5, MAX_SCREEN, 0).unwrap();

        for factor in [1.0, 1.23, 1.5, 2.0, 3.0] {
            camera.relief_factor = factor;
            let frame = camera.frame(rect(), 1.5, MAX_SCREEN, 0).unwrap();
            let expected = reference
                .project(add(origin, scale(up, 50.0 * factor)))
                .unwrap();
            let projected = frame.project(point).unwrap();
            assert!(projected.distance(expected) < 0.001);
            assert!(
                frame
                    .project(target)
                    .unwrap()
                    .distance(reference.project(target).unwrap())
                    < 0.001
            );

            let offset = sub(point, origin).map(|component| component as f32);
            let clip = frame.clip_from_mesh_origin(origin);
            let [x, y, _, w] = std::array::from_fn(|row| {
                clip[3][row]
                    + (0..3)
                        .map(|column| offset[column] * clip[column][row])
                        .sum::<f32>()
            });
            let gpu = frame.screen_from_ndc(f64::from(x / w), f64::from(y / w));
            assert!(gpu.distance(projected) < 0.001);
            assert!(length(sub(frame.world_at_depth(projected, f64::from(w)), point)) < 0.002);
            let ray = frame.ray(projected).unwrap();
            let offset = sub(point, ray.origin);
            assert!(length(cross(offset, ray.direction)) < 0.002);
            assert!((0.0..ray.max_distance_m).contains(&dot(offset, ray.direction)));
        }
    }

    #[test]
    fn zoom_keeps_a_measured_off_center_point_under_the_cursor() {
        let viewport = Rect::from_min_size(egui::pos2(16.0, 39.0), egui::vec2(900.0, 620.0));
        let mut camera = camera_at(47.5, 179.995, 13.0);
        camera.bearing_deg = 74.0;
        camera.tilt_deg = 53.0;
        camera.target_elevation_m = 300.0;
        for delta in [0.45, -0.55, 2.0, -2.0] {
            let frame = camera.frame(viewport, 1.5, MAX_SCREEN, 0).unwrap();
            let pointer = viewport.center() + egui::vec2(142.0, 130.0);
            let ray = frame.ray(pointer).unwrap();
            let point = frame.ground_position(pointer, 480.0).unwrap();
            let world = geo_to_world(point, 480.0);
            let hit = dot(sub(world, ray.origin), ray.direction);
            let frame_at = |center| {
                let mut next = camera;
                next.anchor = ViewAnchor {
                    center,
                    zoom: camera.anchor.zoom + delta,
                };
                next.target_elevation_m += 12.0;
                next.frame(viewport, 1.5, MAX_SCREEN, 1)
            };
            let center = frame.zoom_center(pointer, Some(hit), camera.target_elevation_m, frame_at);
            let projected = frame_at(center).unwrap().project(world).unwrap();
            assert!(
                projected.distance(pointer) < 0.15,
                "{delta} {projected:?} {pointer:?}"
            );
        }
    }

    #[test]
    fn sky_zoom_keeps_an_off_center_screen_pivot() {
        let mut camera = camera_at(45.0, -122.0, 15.0);
        camera.tilt_deg = MAX_TILT_DEG;
        let frame = camera.frame(rect(), 1.5, MAX_SCREEN, 0).unwrap();
        let cursor = rect().left_top() + egui::vec2(79.0, 7.0);
        assert!(frame.ground_position(cursor, 0.0).is_none());
        let target = geo_to_world(camera.anchor.center, 0.0);
        let pivot = frame.world_at_depth(cursor, dot(frame.forward, sub(target, frame.eye)));
        let frame_at = |center| {
            let mut zoomed = camera;
            zoomed.anchor = ViewAnchor { center, zoom: 15.7 };
            zoomed.frame(rect(), 1.5, MAX_SCREEN, 1)
        };
        let center = frame.zoom_center(cursor, None, 0.0, frame_at);
        assert_ne!(center, camera.anchor.center);
        let next = frame_at(center).unwrap().project(pivot).unwrap();
        assert!(next.distance(cursor) < 0.15, "{next:?} {cursor:?}");
    }

    #[test]
    fn target_projection_and_ray_use_rounded_physical_viewport() {
        let camera = camera_at(47.1, -121.9, 15.0);
        let target = geo_to_world(camera.anchor.center, 0.0);
        for (dpi, width) in [(1.0, 101), (1.5, 151), (2.0, 200)] {
            let frame = camera.frame(rect(), dpi, MAX_SCREEN, 11).unwrap();
            assert_eq!(frame.physical_size[0], width);
            let expected = egui::pos2(
                (frame.physical_origin[0] as f32 + frame.physical_size[0] as f32 * 0.5) / dpi,
                (frame.physical_origin[1] as f32 + frame.physical_size[1] as f32 * 0.5) / dpi,
            );
            let projected = frame.project(target).unwrap();
            assert!(projected.distance(expected) < 1e-4);
            let ray = frame.ray(projected).unwrap();
            let target_offset = sub(target, ray.origin);
            assert!(length(cross(target_offset, ray.direction)) < 0.002);
            assert!(dot(target_offset, ray.direction) < ray.max_distance_m);
            assert_eq!(frame.generation, 11);
        }
    }

    #[test]
    fn coverage_ray_samples_the_rendered_pixel_center() {
        let dpi = 1.5;
        let frame = camera_at(47.1, -121.9, 15.0)
            .frame(rect(), dpi, MAX_SCREEN, 3)
            .unwrap();
        let pointer = egui::pos2(120.15, 50.08);
        let pixel = frame.physical_pixel(pointer).unwrap();
        let center = egui::pos2(
            ((frame.physical_origin[0] + pixel[0]) as f32 + 0.5) / dpi,
            ((frame.physical_origin[1] + pixel[1]) as f32 + 0.5) / dpi,
        );
        let hit = frame.pixel_ray(pointer).unwrap();
        let center_ray = frame.ray(center).unwrap();
        assert!(length(sub(hit.direction, center_ray.direction)) < 1e-7);
    }

    #[test]
    fn clips_to_screen_and_projection_rejects_points_behind_near() {
        let camera = camera_at(0.0, 0.0, 11.0);
        let frame = camera
            .frame(
                Rect::from_min_max(egui::pos2(-100.0, -2.0), egui::pos2(25.0, 30.0)),
                2.0,
                [50, 40],
                0,
            )
            .unwrap();
        assert_eq!(frame.physical_origin, [0, 0]);
        assert_eq!(frame.physical_size, [50, 40]);
        assert_eq!(
            frame.project(geo_to_world(camera.anchor.center, 0.0)),
            Some(egui::pos2(12.5, 10.0))
        );
        assert!(frame.ray(egui::pos2(-0.01, 2.0)).is_none());
        assert!(frame.ray(egui::pos2(24.0, 20.01)).is_none());
        let behind_near = add(frame.eye(), scale(frame.forward, frame.near * 0.5));
        assert!(frame.project(behind_near).is_none());
    }

    #[test]
    fn wrapped_bearing_and_tilt_limits_produce_the_same_frames() {
        let mut a = camera_at(48.0, -120.0, 12.0);
        let mut b = a;
        a.bearing_deg = -15.0;
        b.bearing_deg = 345.0;
        a.tilt_deg = 99.0;
        b.tilt_deg = MAX_TILT_DEG;
        let frame = |camera: SceneCamera| camera.frame(rect(), 1.5, MAX_SCREEN, 0).unwrap();
        assert_eq!(frame(a).eye(), frame(b).eye());
        a.tilt_deg = -1.0;
        b.tilt_deg = 0.0;
        assert_eq!(frame(a).eye(), frame(b).eye());
    }

    #[test]
    fn dateline_and_high_latitude_round_trip() {
        let mut camera = camera_at(MAX_MERCATOR_LATITUDE, 180.0, 9.0);
        camera.tilt_deg = 21.0;
        let frame = camera.frame(rect(), 1.5, MAX_SCREEN, 0).unwrap();
        let west = GeoPoint {
            lat: 85.04,
            lon: 179.99,
        };
        let east = GeoPoint {
            lat: 85.04,
            lon: -179.99,
        };
        let world_west = geo_to_world(west, 205.0);
        let world_east = geo_to_world(east, 205.0);
        assert!((190.0..200.0).contains(&length(sub(world_east, world_west))));
        let screen_west = frame.project(world_west).unwrap();
        let screen_east = frame.project(world_east).unwrap();
        assert!(screen_west.x < screen_east.x && screen_west.distance(screen_east) < 35.0);
        for (expected, world, screen) in [
            (west, world_west, screen_west),
            (east, world_east, screen_east),
        ] {
            let (actual, height) = world_to_geo(world);
            assert!((expected.lat - actual.lat).abs() < 1e-9);
            assert!((expected.lon - actual.lon).abs() < 1e-9);
            assert!((height - 205.0).abs() < 1e-6);
            let ray = frame.ray(screen).unwrap();
            assert!(length(cross(sub(world, ray.origin), ray.direction)) < 0.002);
        }
    }

    #[test]
    fn eye_clears_late_steep_terrain_after_orbit_and_zoom() {
        let mut camera = camera_at(47.1, -121.9, 13.0);
        camera.target_elevation_m = 400.0;
        camera.tilt_deg = MAX_TILT_DEG;
        let target = geo_to_world(camera.anchor.center, camera.target_elevation_m);
        for (bearing, zoom) in [(0.0, 13.0), (120.0, 15.0), (315.0, 18.0)] {
            camera.bearing_deg = bearing;
            camera.anchor.zoom = zoom;
            camera.minimum_eye_elevation_m = None;
            let provisional = camera.frame(rect(), 1.5, MAX_SCREEN, 0).unwrap();
            let distance = length(sub(provisional.eye(), target));
            let uphill_elevation =
                camera.target_elevation_m + 0.6 * distance * MAX_TILT_DEG.to_radians().sin();
            assert!(world_to_geo(provisional.eye()).1 < uphill_elevation);
            camera.minimum_eye_elevation_m = Some(uphill_elevation + 4.0);
            let resolved = camera.frame(rect(), 1.5, MAX_SCREEN, 1).unwrap();
            assert!(world_to_geo(resolved.eye()).1 >= uphill_elevation + 3.99);
            assert!(
                resolved
                    .project(target)
                    .unwrap()
                    .distance(provisional.project(target).unwrap())
                    < 1e-3
            );
        }
    }

    #[test]
    fn regional_overview_reaches_distant_sites_and_keeps_zooming_responsive() {
        let mut camera = camera_at(0.0, 0.0, MIN_ZOOM);
        camera.tilt_deg = MAX_TILT_DEG;
        let rect = Rect::from_min_size(Pos2::ZERO, egui::vec2(1920.0, 1080.0));
        let frame = camera.frame(rect, 1.0, MAX_SCREEN, 0).unwrap();
        assert!((frame.target_distance_m - 720_000.0).abs() < 0.01);
        let site = geo_to_world(
            GeoPoint {
                lat: 10.0,
                lon: 0.0,
            },
            0.0,
        );
        let screen = frame.project(site).unwrap();
        let hit = frame.ground_position(screen, 0.0).unwrap();
        assert!((hit.lat - 10.0).abs() < 0.001);
        camera.anchor.zoom = frame.minimum_zoom() + 1.0;
        let closer = camera.frame(rect, 1.0, MAX_SCREEN, 0).unwrap();
        assert!((closer.target_distance_m - 360_000.0).abs() < 0.01);
    }

    #[test]
    fn tilted_local_view_keeps_links_beyond_five_camera_distances() {
        let mut camera = camera_at(0.0, 0.0, 14.0);
        camera.tilt_deg = MAX_TILT_DEG;
        let rect = Rect::from_min_size(Pos2::ZERO, egui::vec2(1920.0, 1080.0));
        let frame = camera.frame(rect, 1.0, MAX_SCREEN, 0).unwrap();
        let link = [-0.1, 0.1].map(|lon| geo_to_world(GeoPoint { lat: 0.53, lon }, 10.0));
        assert!(link.iter().all(|&point| frame.project(point).is_some()));
        let clipped = frame.clip_segment(link).unwrap();
        assert!(clipped[0].1 > 5.0 * frame.target_distance_m);
        assert!(frame.ground_footprint(0.0).iter().any(|p| p.lat > 0.53));
    }

    #[test]
    fn reversed_depth_separates_one_metre_at_the_regional_limit() {
        let mut camera = camera_at(0.0, 0.0, MIN_ZOOM);
        camera.tilt_deg = 0.0;
        let frame = camera
            .frame(
                egui::Rect::from_min_max(Pos2::ZERO, egui::pos2(1920.0, 1080.0)),
                1.0,
                MAX_SCREEN,
                0,
            )
            .unwrap();
        let depth_at = |distance| {
            let translation =
                frame.clip_from_mesh_origin(add(frame.eye(), scale(frame.forward, distance)))[3];
            translation[2] / translation[3]
        };
        assert!((depth_at(frame.near) - 1.0).abs() < 1e-6);
        assert!(depth_at(frame.far).abs() < 1e-8);
        for distance in [frame.near + 1.0, frame.far * 0.95] {
            assert!(depth_at(distance) > depth_at(distance + 1.0));
        }
    }

    #[test]
    fn footprint_depth_rays_match_normalized_rays_at_frustum_edges_and_sky() {
        let viewport = Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 650.0));
        for (zoom, bearing, tilt) in [(9.0, 270.0, 61.0), (15.0, 28.0, 67.0)] {
            let mut camera = camera_at(63.0, 179.992, zoom);
            camera.bearing_deg = bearing;
            camera.tilt_deg = tilt;
            camera.target_elevation_m = 250.0;
            let frame = camera.frame(viewport, 1.5, MAX_SCREEN, 0).unwrap();
            let elevation = 250.0;
            let normalized_hit = |x, y| intersect_ellipsoid(frame.ray_from_ndc(x, y), elevation);
            let mut expected = vec![normalized_hit(0.0, 0.0).unwrap()];
            for step in 0..=12 {
                let across = f64::from(step) / 6.0 - 1.0;
                for (x, y) in [(across, -1.0), (across, 1.0), (-1.0, across), (1.0, across)] {
                    let hit = normalized_hit(x, y).unwrap_or_else(|| {
                        let (mut low, mut high, mut last) = (0.0, 1.0, expected[0]);
                        for _ in 0..10 {
                            let middle = (low + high) * 0.5;
                            if let Some(hit) = normalized_hit(x * middle, y * middle) {
                                low = middle;
                                last = hit;
                            } else {
                                high = middle;
                            }
                        }
                        last
                    });
                    expected.push(hit);
                }
            }
            let actual = frame.ground_footprint(elevation);
            assert_eq!(actual.len(), expected.len());
            for (actual, expected) in actual.into_iter().zip(expected) {
                assert!(
                    length(sub(
                        geo_to_world(actual, elevation),
                        geo_to_world(expected, elevation)
                    )) < 0.002
                );
            }
        }
    }
}
