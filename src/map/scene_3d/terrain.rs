//! Cache-only height sampling, mesh streaming, and terrain intersections.

use super::camera::{MAX_MERCATOR_LATITUDE, SceneFrame, SceneRay, geo_to_world};
use super::imagery::ImageryTile;
use super::raycast::{IndexedHit, TerrainRay, TerrainRayIndex};
use super::render::{SceneMesh, SceneTexture, SceneVertex};
pub(crate) use crate::engine::terrain::GeoPoint;
use crate::engine::{
    disk_cache::{CacheCategory, clear_revision},
    itm_dsm::{self, GeoBounds},
    propagation::PropagationSettings,
    terrain::{RasterBounds, SceneElevation, TerrainManager},
};
use std::f64::consts::PI;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const SEGMENTS: usize = 32;
const GRID_SIDE: usize = SEGMENTS + 1;
const MAX_TILES: usize = 48;
const MAX_SURFACE_SAMPLE_SPACING_M: f64 = 40.0;
const PENDING_RETRY: Duration = Duration::from_secs(2);
pub(super) const MAX_IMAGERY_SUBDIVISION: u8 = SEGMENTS.ilog2() as u8;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct TileKey {
    pub zoom: u8,
    pub x: u32,
    pub y: u32,
}

impl TileKey {
    pub(crate) fn point(self, uv: [f64; 2]) -> GeoPoint {
        let side = f64::from(1_u32 << self.zoom);
        let u = (f64::from(self.x) + uv[0]).rem_euclid(side) / side;
        let v = (f64::from(self.y) + uv[1]) / side;
        GeoPoint {
            lat: (PI * (1.0 - 2.0 * v)).sinh().atan().to_degrees(),
            lon: u * 360.0 - 180.0,
        }
    }

    pub(crate) fn uv(self, point: GeoPoint) -> Option<[f64; 2]> {
        if !point.lat.is_finite()
            || !point.lon.is_finite()
            || point.lat.abs() > MAX_MERCATOR_LATITUDE + 1e-10
        {
            return None;
        }
        let side = f64::from(1_u32 << self.zoom);
        let west = f64::from(self.x) / side * 360.0 - 180.0;
        let mut delta = (point.lon - west).rem_euclid(360.0);
        if delta > 360.0 - 1e-12 {
            delta -= 360.0;
        }
        let u = delta * side / 360.0;
        let v = mercator_y(point.lat) * side - f64::from(self.y);
        let epsilon = f64::EPSILON * side * 16.0;
        [u, v]
            .iter()
            .all(|value| *value >= -epsilon && *value <= 1.0 + epsilon)
            .then(|| [u.clamp(0.0, 1.0), v.clamp(0.0, 1.0)])
    }

    pub(crate) fn bounds(self) -> RasterBounds {
        crate::map::tiles::tile_bounds(self.into())
    }

    fn parent(self, zoom: u8) -> Self {
        let shift = self.zoom - zoom;
        Self {
            zoom,
            x: self.x >> shift,
            y: self.y >> shift,
        }
    }

    pub(super) fn children(self) -> [Self; 4] {
        std::array::from_fn(|i| Self {
            zoom: self.zoom + 1,
            x: self.x * 2 + (i as u32 & 1),
            y: self.y * 2 + (i as u32 >> 1),
        })
    }
}

impl From<TileKey> for walkers::TileId {
    fn from(key: TileKey) -> Self {
        Self {
            zoom: key.zoom,
            x: key.x,
            y: key.y,
        }
    }
}

fn mercator_y(latitude: f64) -> f64 {
    (1.0 - latitude
        .clamp(-MAX_MERCATOR_LATITUDE, MAX_MERCATOR_LATITUDE)
        .to_radians()
        .tan()
        .asinh()
        / PI)
        / 2.0
}

#[derive(Clone, Copy)]
struct Footprint {
    west: f64,
    east: f64,
    south: f64,
    north: f64,
}

impl Footprint {
    fn from_frame(frame: &SceneFrame) -> Self {
        let center = frame.anchor.center;
        let mut footprint = Self {
            west: center.lon,
            east: center.lon,
            south: center.lat,
            north: center.lat,
        };
        // Estimate the ground envelope around the current target height.
        // At close range a sea-level ray can hit kilometres behind a ridge.
        for point in frame
            .terrain_elevation_range()
            .into_iter()
            .flat_map(|height| frame.ground_footprint(height))
        {
            let lon = center.lon + (point.lon - center.lon + 180.0).rem_euclid(360.0) - 180.0;
            let lat = point
                .lat
                .clamp(-MAX_MERCATOR_LATITUDE, MAX_MERCATOR_LATITUDE);
            footprint.west = footprint.west.min(lon);
            footprint.east = footprint.east.max(lon);
            footprint.south = footprint.south.min(lat);
            footprint.north = footprint.north.max(lat);
        }
        footprint
    }

    fn split(self) -> Vec<RasterBounds> {
        let mut west = self.west;
        let mut east = self.east;
        if west < -180.0 {
            west += 360.0;
            east += 360.0;
        }
        let bounds = |west, east| RasterBounds {
            west,
            east,
            south: self.south,
            north: self.north,
        };
        if east <= 180.0 {
            vec![bounds(west, east)]
        } else {
            vec![bounds(west, 180.0), bounds(-180.0, east - 360.0)]
        }
    }

    fn tiles(self, zoom: u8) -> Option<Vec<TileKey>> {
        let side = 1_i64 << zoom;
        let x = |lon: f64| ((lon + 180.0) / 360.0 * side as f64).floor() as i64;
        let y = |lat| {
            (mercator_y(lat) * side as f64)
                .floor()
                .clamp(0.0, (side - 1) as f64) as u32
        };
        let west = x(self.west);
        let east = x(self.east);
        let north = y(self.north);
        let south = y(self.south);
        let count = (east - west + 1) * i64::from(south - north + 1);
        if count > MAX_TILES as i64 {
            return None;
        }
        let mut tiles = Vec::with_capacity(count as usize);
        for y in north..=south {
            for x in west..=east {
                tiles.push(TileKey {
                    zoom,
                    x: x.rem_euclid(side) as u32,
                    y,
                });
            }
        }
        tiles.sort_unstable();
        tiles.dedup();
        Some(tiles)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Elevation {
    Land(f64),
    Water(f64),
    Surface(f64),
    AssumedOcean(f64),
    Pending,
    Unavailable,
}

impl Elevation {
    fn measured(self) -> Option<f64> {
        match self {
            Self::Land(z) | Self::Water(z) | Self::Surface(z) => Some(z),
            _ => None,
        }
    }

    fn visual_height(self) -> f64 {
        match self {
            Self::Land(z) | Self::Water(z) | Self::Surface(z) | Self::AssumedOcean(z) => z,
            Self::Pending | Self::Unavailable => 0.0,
        }
    }

    fn color(self) -> [u8; 4] {
        match self {
            Self::Land(_) => [190, 197, 185, 255],
            Self::Surface(_) => [85, 168, 186, 255],
            Self::Water(_) => [162, 187, 200, 255],
            Self::AssumedOcean(_) => [183, 198, 202, 255],
            Self::Pending | Self::Unavailable => [203, 204, 199, 255],
        }
    }

    fn imagery_color(self) -> [u8; 4] {
        match self {
            Self::Surface(_) => [124, 211, 230, 255],
            _ => [255; 4],
        }
    }
}

pub(crate) struct TerrainTile {
    pub key: TileKey,
    origin: [f64; 3],
    center: [f64; 3],
    radius: f64,
    elevations: Box<[Elevation]>,
    bare_earth: Option<BareEarthTile>,
    neutral: Arc<[SceneVertex]>,
    textured: Arc<[SceneVertex]>,
    indices: Arc<[u32]>,
    mixed_indices: Option<[Arc<[u32]>; 2]>,
    measured_prefix: Option<Box<[u16]>>,
    ray_index: TerrainRayIndex,
    measured_vertices: usize,
    has_surface: bool,
    // Only complete, directly sampled bare earth can bypass a later batch.
    sampled_dem: Option<(u64, u32)>,
}

struct BareEarthTile {
    elevations: Box<[Elevation]>,
    positions: Box<[[f32; 3]]>,
    ray_index: TerrainRayIndex,
}

impl TerrainTile {
    fn build(key: TileKey, elevations: Box<[Elevation]>, indices: &Arc<[u32]>) -> Self {
        Self::build_with_ground(key, elevations, Vec::new(), indices)
    }

    fn build_with_ground(
        key: TileKey,
        elevations: Box<[Elevation]>,
        ground: Vec<Elevation>,
        indices: &Arc<[u32]>,
    ) -> Self {
        let origin = geo_to_world(key.point([0.5, 0.5]), 0.0);
        let center = geo_to_world(
            key.point([0.5, 0.5]),
            elevations[elevations.len() / 2].visual_height(),
        );
        // One transform per row and column for both relief and ground picking.
        let axes: [_; GRID_SIDE] = std::array::from_fn(|i| {
            let uv = i as f64 / SEGMENTS as f64;
            let point = key.point([uv, uv]);
            (
                super::camera::LatitudeBand::new(point.lat),
                super::camera::longitude_axes(point.lon),
            )
        });
        let position_at = |index: usize, height: f64| {
            axes[index / GRID_SIDE]
                .0
                .world(axes[index % GRID_SIDE].1, height)
        };
        let mut radius_squared = 0.0_f64;
        let mut neutral = Vec::with_capacity(elevations.len());
        let mut textured = Vec::with_capacity(elevations.len());
        let mut measured_vertices = 0;
        let mut has_surface = false;
        for (index, elevation) in elevations.iter().copied().enumerate() {
            let uv = grid_uv(index);
            let world = position_at(index, elevation.visual_height());
            let delta = subtract(world, center);
            radius_squared = radius_squared.max(dot(delta, delta));
            let position = std::array::from_fn(|axis| (world[axis] - origin[axis]) as f32);
            measured_vertices += usize::from(elevation.measured().is_some());
            has_surface |= matches!(elevation, Elevation::Surface(_));
            let uv = uv.map(|coordinate| coordinate as f32);
            neutral.push(SceneVertex {
                position,
                color: elevation.color(),
                uv,
                pick_id: 0,
                stroke: [0; 2],
            });
            textured.push(SceneVertex {
                position,
                color: elevation.imagery_color(),
                uv,
                pick_id: 0,
                stroke: [0; 2],
            });
        }
        shade_relief(key, &elevations, &mut neutral, &mut textured);
        let mixed = (measured_vertices > 0 && measured_vertices < elevations.len()).then(|| {
            let mut measured = Vec::new();
            let mut reference = Vec::new();
            let mut prefix = vec![0];
            for face in indices.as_chunks::<3>().0 {
                let destination = if face
                    .iter()
                    .all(|&i| elevations[i as usize].measured().is_some())
                {
                    &mut measured
                } else {
                    &mut reference
                };
                destination.extend_from_slice(face);
                prefix.push(measured.len() as u16);
            }
            (
                [Arc::<[u32]>::from(measured), Arc::<[u32]>::from(reference)],
                prefix.into_boxed_slice(),
            )
        });
        let (mixed_indices, measured_prefix) = mixed.map_or((None, None), |(indices, prefix)| {
            (Some(indices), Some(prefix))
        });
        let measured_indices: &[u32] = match &mixed_indices {
            Some([measured, _]) => measured.as_ref(),
            None if measured_vertices > 0 => indices.as_ref(),
            None => &[],
        };
        let ray_index = TerrainRayIndex::build(measured_indices, |index| neutral[index].position);
        let bare_earth = has_surface.then(|| {
            let ground = if ground.is_empty() {
                vec![Elevation::Unavailable; elevations.len()]
            } else {
                ground
            };
            let positions: Box<[[f32; 3]]> = ground
                .iter()
                .enumerate()
                .map(|(index, elevation)| {
                    let world = position_at(index, elevation.visual_height());
                    std::array::from_fn(|axis| (world[axis] - origin[axis]) as f32)
                })
                .collect();
            let measured = |elevation: &Elevation| {
                matches!(elevation, Elevation::Land(_) | Elevation::Water(_))
            };
            let ray_index = if ground.iter().all(measured) {
                TerrainRayIndex::build(indices, |index| positions[index])
            } else {
                let measured: Vec<_> = indices
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .filter(|face| face.iter().all(|&index| measured(&ground[index as usize])))
                    .flatten()
                    .copied()
                    .collect();
                TerrainRayIndex::build(&measured, |index| positions[index])
            };
            BareEarthTile {
                elevations: ground.into_boxed_slice(),
                positions,
                ray_index,
            }
        });
        Self {
            key,
            origin,
            center,
            // Include reference vertices and allow for f32 GPU rounding.
            radius: radius_squared.sqrt() + 1.0,
            elevations,
            bare_earth,
            neutral: neutral.into(),
            textured: textured.into(),
            indices: Arc::clone(indices),
            mixed_indices,
            measured_prefix,
            ray_index,
            measured_vertices,
            has_surface,
            sampled_dem: None,
        }
    }

    pub(crate) fn meshes(
        &self,
        patch: TileKey,
        base: Option<ImageryTile>,
        coverage: Option<Arc<SceneTexture>>,
        overlay_opacity: f32,
        overlay_multiply: bool,
    ) -> impl Iterator<Item = SceneMesh> {
        let (base, base_uv_transform, vertices) = match base {
            Some(imagery) => (Some(imagery.texture), imagery.uv_transform, &self.textured),
            None => (None, SceneMesh::IDENTITY_UV, &self.neutral),
        };
        let all = self.patch_indices(patch);
        let draw =
            |indices: &Arc<[u32]>, range: std::ops::Range<u32>, overlay, reference_surface| {
                (!range.is_empty()).then(|| SceneMesh {
                    origin: self.origin,
                    vertices: Arc::clone(vertices),
                    indices: Arc::clone(indices),
                    index_range: Some(range),
                    base: base.clone(),
                    base_uv_transform,
                    overlay,
                    obstruction: None,
                    overlay_opacity,
                    overlay_multiply,
                    reference_surface,
                })
            };
        let meshes = match &self.mixed_indices {
            Some([measured, reference]) => {
                let prefix = self
                    .measured_prefix
                    .as_ref()
                    .expect("mixed terrain face counts");
                let start = u32::from(prefix[all.start as usize / 3]);
                let end = u32::from(prefix[all.end as usize / 3]);
                [
                    draw(measured, start..end, coverage, false),
                    draw(reference, all.start - start..all.end - end, None, true),
                ]
            }
            None if self.measured_vertices > 0 => [draw(&self.indices, all, coverage, false), None],
            None => [draw(&self.indices, all, None, true), None],
        };
        meshes.into_iter().flatten()
    }

    fn patch_indices(&self, patch: TileKey) -> std::ops::Range<u32> {
        let depth = patch.zoom - self.key.zoom;
        let mut first_cell = 0;
        for level in (0..depth).rev() {
            let quadrant = ((patch.x >> level) & 1) + 2 * ((patch.y >> level) & 1);
            first_cell = first_cell * 4 + quadrant;
        }
        let cells = (SEGMENTS as u32 >> depth).pow(2);
        first_cell * cells * 6..(first_cell + 1) * cells * 6
    }

    pub(super) fn in_view(&self, frame: &SceneFrame) -> bool {
        frame.sphere_in_view(self.center, self.radius)
    }

    pub(crate) fn coverage_span_px(&self, frame: &SceneFrame) -> f32 {
        let bounds = self.patch_screen_bounds(self.key, frame);
        if bounds.is_positive() {
            bounds.size().max_elem() * frame.pixels_per_point()
        } else {
            0.0
        }
    }

    pub(super) fn patch_screen_bounds(&self, patch: TileKey, frame: &SceneFrame) -> egui::Rect {
        let depth = patch.zoom - self.key.zoom;
        let side = SEGMENTS >> depth;
        let mask = (1 << depth) - 1;
        let x0 = (patch.x & mask) as usize * side;
        let y0 = (patch.y & mask) as usize * side;
        let mut rect = egui::Rect::NOTHING;
        for y in [y0, y0 + side / 2, y0 + side] {
            for x in [x0, x0 + side / 2, x0 + side] {
                let vertex = self.neutral[y * GRID_SIDE + x];
                let world = std::array::from_fn(|axis| {
                    self.origin[axis] + f64::from(vertex.position[axis])
                });
                if let Some(point) = frame.project_unclipped(world) {
                    rect.extend_with(point);
                }
            }
        }
        rect.intersect(frame.rect)
    }

    pub(crate) fn elevation(&self, point: GeoPoint) -> Option<f64> {
        self.interpolated_elevation(point, true)?.measured()
    }

    fn ground_elevations(&self) -> &[Elevation] {
        self.bare_earth
            .as_ref()
            .map_or(&self.elevations, |tile| &tile.elevations)
    }

    fn interpolated_elevation(&self, point: GeoPoint, allow_surface: bool) -> Option<Elevation> {
        let [u, v] = self
            .key
            .uv(point)?
            .map(|coordinate| coordinate * SEGMENTS as f64);
        let x = (u as usize).min(SEGMENTS - 1);
        let y = (v as usize).min(SEGMENTS - 1);
        let [s, t] = [u - x as f64, v - y as f64];
        let [nw, ne, sw, se] = grid_corners(x, y);
        let (triangle, weights) = if s + t <= 1.0 {
            ([nw, ne, sw], [1.0 - s - t, s, t])
        } else {
            ([se, sw, ne], [s + t - 1.0, 1.0 - s, 1.0 - t])
        };
        let grid = if allow_surface {
            &self.elevations
        } else {
            self.ground_elevations()
        };
        let elevations = triangle.map(|index| grid[index]);
        let has_surface = elevations
            .iter()
            .any(|sample| matches!(sample, Elevation::Surface(_)));
        if has_surface && !allow_surface {
            return None;
        }
        let [a, b, c] = elevations.map(Elevation::measured);
        let height = a? * weights[0] + b? * weights[1] + c? * weights[2];
        Some(if has_surface {
            Elevation::Surface(height)
        } else if elevations
            .iter()
            .all(|sample| matches!(sample, Elevation::Water(_)))
        {
            Elevation::Water(height)
        } else {
            Elevation::Land(height)
        })
    }

    fn intersect(&self, ray: &TerrainRay, nearest: f64, bare_earth: bool) -> Option<IndexedHit> {
        if bare_earth && let Some(ground) = &self.bare_earth {
            ground
                .ray_index
                .hit(ray, self.origin, nearest, |index| ground.positions[index])
        } else {
            self.ray_index.hit(ray, self.origin, nearest, |index| {
                self.neutral[index].position
            })
        }
    }
}

fn shade_relief(
    key: TileKey,
    elevations: &[Elevation],
    neutral: &mut [SceneVertex],
    textured: &mut [SceneVertex],
) {
    let center = key.point([0.5, 0.5]);
    let (sin_lat, cos_lat) = center.lat.to_radians().sin_cos();
    let (sin_lon, cos_lon) = center.lon.to_radians().sin_cos();
    let east = [-sin_lon, cos_lon, 0.0];
    let north = [-sin_lat * cos_lon, -sin_lat * sin_lon, cos_lat];
    let up = [cos_lat * cos_lon, cos_lat * sin_lon, sin_lat];
    let light = std::array::from_fn(|axis| 0.8 * up[axis] - 0.42 * east[axis] + 0.42 * north[axis]);
    for y in 1..SEGMENTS {
        for x in 1..SEGMENTS {
            let center = y * GRID_SIDE + x;
            let neighbors = [
                center - 1,
                center + 1,
                center + GRID_SIDE,
                center - GRID_SIDE,
            ];
            if elevations[center].measured().is_none()
                || neighbors
                    .iter()
                    .any(|&index| elevations[index].measured().is_none())
            {
                continue;
            }
            let [west, east, south, north] = neighbors.map(|i| neutral[i].position.map(f64::from));
            let normal = cross(subtract(east, west), subtract(north, south));
            let length = dot(normal, normal).sqrt();
            if length <= f64::EPSILON {
                continue;
            }
            // Keep the common border at its original brightness so both tile
            // workers' central differences meet at exactly the same color.
            let diffuse = dot(normal, light) / length;
            let factor = (1.0 + (diffuse - 0.8) * 0.32).clamp(0.76, 1.0);
            for vertex in [&mut neutral[center], &mut textured[center]] {
                for value in &mut vertex.color[..3] {
                    *value = (f64::from(*value) * factor).round() as u8;
                }
            }
        }
    }
}

fn grid_uv(index: usize) -> [f64; 2] {
    [
        (index % GRID_SIDE) as f64 / SEGMENTS as f64,
        (index / GRID_SIDE) as f64 / SEGMENTS as f64,
    ]
}

fn grid_corners(x: usize, y: usize) -> [usize; 4] {
    let nw = y * GRID_SIDE + x;
    [nw, nw + 1, nw + GRID_SIDE, nw + GRID_SIDE + 1]
}

fn mesh_indices() -> Arc<[u32]> {
    fn push_patch(indices: &mut Vec<u32>, x: usize, y: usize, side: usize) {
        if side == 1 {
            let [nw, ne, sw, se] = grid_corners(x, y);
            indices.extend([nw, sw, ne, se, ne, sw].map(|index| index as u32));
        } else {
            let half = side / 2;
            for [col, row] in [[x, y], [x + half, y], [x, y + half], [x + half, y + half]] {
                push_patch(indices, col, row, half);
            }
        }
    }
    let mut indices = Vec::with_capacity(SEGMENTS * SEGMENTS * 6);
    push_patch(&mut indices, 0, 0, SEGMENTS);
    indices.into()
}

fn subtract(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|axis| a[axis] - b[axis])
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a.into_iter().zip(b).map(|(a, b)| a * b).sum()
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TerrainHit {
    pub point: GeoPoint,
    pub tile: TileKey,
    pub uv: [f64; 2],
    pub distance_m: f64,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct TerrainStatus {
    pub ready: usize,
    pub pending: usize,
    pub missing: usize,
    pub surface_ready: bool,
    pub surface_scale: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct TerrainInputs {
    configuration: u64,
    deletion: u64,
    cache_clear: u64,
}

impl TerrainInputs {
    fn capture(manager: &TerrainManager) -> Self {
        Self {
            configuration: manager.configuration_revision(),
            deletion: manager.scene_deletion_revision(),
            cache_clear: clear_revision(CacheCategory::Terrain),
        }
    }
}

struct TerrainTileRequest {
    keys: Vec<TileKey>,
    input_generation: usize,
    inputs: TerrainInputs,
    manager: TerrainManager,
    center: GeoPoint,
    footprint: GeoBounds,
    surface_settings: Option<PropagationSettings>,
    retained: Vec<Arc<TerrainTile>>,
    retained_surface_version: Option<u64>,
    reusable_ground_version: Option<u64>,
    show_reference: bool,
    wake: Arc<dyn Fn() + Send + Sync>,
}

struct TerrainBatch {
    tiles: Vec<Arc<TerrainTile>>,
    pending: bool,
    version: TerrainVersion,
    surface_scale: bool,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
struct TerrainVersion {
    dem: u64,
    surface: u64,
}

impl TerrainVersion {
    fn capture(manager: &TerrainManager, show_surface: bool) -> Self {
        Self {
            dem: manager.terrain_data_version(),
            surface: if show_surface {
                itm_dsm::data_revision()
            } else {
                0
            },
        }
    }
}

enum TerrainReply {
    Reference(usize, Vec<Arc<TerrainTile>>),
    Complete(usize, Vec<TileKey>, Option<TerrainBatch>),
}

struct TerrainWorker {
    requests: mpsc::SyncSender<TerrainTileRequest>,
    replies: mpsc::Receiver<TerrainReply>,
}

impl TerrainWorker {
    fn start(cancel: Arc<AtomicUsize>, ctx: egui::Context) -> Self {
        let (requests, work) = mpsc::sync_channel::<TerrainTileRequest>(1);
        let (results, replies) = mpsc::channel();
        std::thread::spawn(move || {
            let indices = mesh_indices();
            for request in work {
                TerrainManager::watch_scene_terrain(&request.wake);
                let current = || {
                    cancel.load(Ordering::Acquire) == request.input_generation
                        && TerrainInputs::capture(&request.manager) == request.inputs
                };
                if request.show_reference && current() {
                    let reference = request
                        .keys
                        .iter()
                        .map(|&key| {
                            Arc::new(TerrainTile::build(
                                key,
                                vec![Elevation::Pending; GRID_SIDE * GRID_SIDE].into(),
                                &indices,
                            ))
                        })
                        .collect();
                    if results
                        .send(TerrainReply::Reference(request.input_generation, reference))
                        .is_err()
                    {
                        break;
                    }
                    ctx.request_repaint();
                }
                let batch = current()
                    .then(|| build_batch(&request, &indices, &cancel, current))
                    .flatten();
                if results
                    .send(TerrainReply::Complete(
                        request.input_generation,
                        request.keys,
                        batch,
                    ))
                    .is_err()
                {
                    break;
                }
                ctx.request_repaint();
            }
        });
        Self { requests, replies }
    }
}

fn build_batch(
    request: &TerrainTileRequest,
    indices: &Arc<[u32]>,
    cancel: &AtomicUsize,
    current: impl Fn() -> bool,
) -> Option<TerrainBatch> {
    let version = TerrainVersion::capture(&request.manager, request.surface_settings.is_some());
    let zoom = request.keys[0].zoom;
    let metres_per_sample = 40_075_017.0 * request.center.lat.to_radians().cos()
        / (f64::from(1_u32 << zoom) * SEGMENTS as f64);
    let surface_scale = metres_per_sample <= MAX_SURFACE_SAMPLE_SPACING_M;
    let show_surface = surface_scale && request.surface_settings.is_some();
    let surfaces = if surface_scale && let Some(settings) = &request.surface_settings {
        itm_dsm::load_cached_display_overlays_for_bounds_with_settings(
            request.footprint,
            settings,
            &current,
        )?
    } else {
        Vec::new()
    };
    // Stabilize overview selection during north/south pans. Round toward
    // finer source data, preserving the sampler's 85 m provider threshold.
    let spacing = metres_per_sample.floor() as u32;
    let mut sampler = request.manager.scene_sampler(f64::from(spacing).max(0.1));
    let mut keys = request.keys.clone();
    keys.sort_by_cached_key(|key| {
        let point = key.point([0.5, 0.5]);
        let dlon = (point.lon - request.center.lon + 180.0).rem_euclid(360.0) - 180.0;
        let dlat = point.lat - request.center.lat;
        ((dlon * request.center.lat.to_radians().cos()).hypot(dlat) * 1e6) as u64
    });
    // One immutable height per shared boundary vertex for the whole draw set.
    // The x coordinate is canonical even across the antimeridian.
    let mut edges = std::collections::HashMap::new();
    let grid_width = (1_u32 << zoom) * SEGMENTS as u32;
    let edge_key = |key: TileKey, x: usize, y: usize| {
        (
            (key.x * SEGMENTS as u32 + x as u32) % grid_width,
            key.y * SEGMENTS as u32 + y as u32,
        )
    };
    let mut tiles = Vec::with_capacity(keys.len());
    // Install all immutable edges first, even when a newly exposed neighbor
    // is nearer the camera. This also keeps the water mask consistent.
    let dem = (version.dem, spacing);
    if request.surface_settings.is_none() {
        keys.retain(|&key| {
            let Some(tile) = request
                .retained
                .iter()
                .find(|tile| tile.key == key && tile.sampled_dem == Some(dem))
            else {
                return true;
            };
            for i in 0..GRID_SIDE {
                for (x, y) in [(i, 0), (i, SEGMENTS), (0, i), (SEGMENTS, i)] {
                    let height = tile.elevations[y * GRID_SIDE + x];
                    edges.insert(edge_key(key, x, y), (height, height, true));
                }
            }
            tiles.push(Arc::clone(tile));
            false
        });
    }
    for key in keys {
        if !current() {
            return None;
        }
        let bounds = key.bounds();
        let tile_bounds = GeoBounds {
            west: bounds.west,
            east: bounds.east,
            south: bounds.south,
            north: bounds.north,
        };
        let tile_surfaces: Vec<_> = surfaces
            .iter()
            .filter(|surface| surface.bounds().intersects(tile_bounds))
            .collect();
        let retained = request
            .retained
            .iter()
            .find(|tile| tile.key.zoom <= key.zoom && key.parent(tile.key.zoom) == tile.key);
        let retain_surface =
            show_surface && request.retained_surface_version == Some(version.surface);
        // Toggling the display can reuse exact DEM samples at the same revision.
        let reuse_ground = retained
            .filter(|tile| tile.key == key && request.reusable_ground_version == Some(version.dem))
            .map(|tile| tile.ground_elevations());
        let known_ground = |elevation: Elevation| {
            matches!(
                elevation,
                Elevation::Land(_) | Elevation::Water(_) | Elevation::AssumedOcean(_)
            )
        };
        let water = if reuse_ground.is_some_and(|samples| samples.iter().copied().all(known_ground))
        {
            None
        } else {
            Some(crate::map::water::WaterMask::global().rasterize(
                bounds,
                SEGMENTS,
                SEGMENTS,
                cancel,
                request.input_generation,
            )?)
        };
        let mut elevations = Vec::with_capacity(GRID_SIDE * GRID_SIDE);
        let mut direct = request.surface_settings.is_none() && reuse_ground.is_none();
        let mut ground_elevations = if show_surface {
            Vec::with_capacity(GRID_SIDE * GRID_SIDE)
        } else {
            Vec::new()
        };
        for y in 0..GRID_SIDE {
            if !current() {
                return None;
            }
            for x in 0..GRID_SIDE {
                let mut sample = || {
                    let point = key.point([x as f64 / SEGMENTS as f64, y as f64 / SEGMENTS as f64]);
                    let prior = reuse_ground
                        .map(|samples| samples[y * GRID_SIDE + x])
                        .filter(|&elevation| known_ground(elevation));
                    let wet = prior.map_or_else(
                        || {
                            water.as_ref().is_some_and(|mask| {
                                mask[y.min(SEGMENTS - 1) * SEGMENTS + x.min(SEGMENTS - 1)] >= 0.5
                            })
                        },
                        |elevation| {
                            matches!(elevation, Elevation::Water(_) | Elevation::AssumedOcean(_))
                        },
                    );
                    let next =
                        prior.unwrap_or_else(|| match sampler.sample(point.lat, point.lon) {
                            SceneElevation::Measured(height) if height.is_finite() && wet => {
                                Elevation::Water(height)
                            }
                            SceneElevation::Measured(height) if height.is_finite() => {
                                Elevation::Land(height)
                            }
                            SceneElevation::AssumedOcean(height) if height.is_finite() => {
                                Elevation::AssumedOcean(height)
                            }
                            SceneElevation::Pending => Elevation::Pending,
                            _ => Elevation::Unavailable,
                        });
                    let ground = retain_elevation(next, retained.map(AsRef::as_ref), point, false);
                    let surface = if wet {
                        None
                    } else {
                        tile_surfaces
                            .iter()
                            .find_map(|surface| {
                                surface
                                    .dsm_elevation_m(point.lat, point.lon)
                                    .filter(|height| height.is_finite())
                                    .map(Elevation::Surface)
                            })
                            .or_else(|| {
                                if !retain_surface || next.measured().is_some() {
                                    return None;
                                }
                                retained?
                                    .interpolated_elevation(point, true)
                                    .filter(|sample| matches!(sample, Elevation::Surface(_)))
                            })
                    };
                    (
                        ground,
                        surface.unwrap_or(ground),
                        prior.is_none() && next.measured().is_some(),
                    )
                };
                let (ground, elevation, sampled) =
                    if x == 0 || y == 0 || x == SEGMENTS || y == SEGMENTS {
                        *edges.entry(edge_key(key, x, y)).or_insert_with(sample)
                    } else {
                        sample()
                    };
                direct &= sampled;
                elevations.push(elevation);
                if show_surface {
                    ground_elevations.push(ground);
                }
            }
        }
        let mut tile =
            TerrainTile::build_with_ground(key, elevations.into(), ground_elevations, indices);
        if direct && !sampler.has_pending() {
            tile.sampled_dem = Some(dem);
        }
        tiles.push(Arc::new(tile));
    }
    tiles.sort_unstable_by_key(|tile| tile.key);
    current().then(|| TerrainBatch {
        tiles,
        pending: sampler.has_pending(),
        version,
        surface_scale,
    })
}

fn retain_elevation(
    next: Elevation,
    retained: Option<&TerrainTile>,
    point: GeoPoint,
    retain_surface: bool,
) -> Elevation {
    if next.measured().is_some() {
        return next;
    }
    retained
        .and_then(|tile| tile.interpolated_elevation(point, retain_surface))
        .unwrap_or(next)
}

#[derive(Default)]
pub(crate) struct TerrainCache {
    worker: Option<TerrainWorker>,
    manager: Option<TerrainManager>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    cancel: Arc<AtomicUsize>,
    inputs: Option<TerrainInputs>,
    active: bool,
    footprint: Vec<RasterBounds>,
    footprint_frame: Option<(SceneFrame, Footprint)>,
    target: Vec<TileKey>,
    coarse: Vec<TileKey>,
    attempted: Vec<TileKey>,
    tiles: Vec<Arc<TerrainTile>>,
    version: TerrainVersion,
    display_generation: u64,
    retry: Option<Instant>,
    reference: bool,
    surface_settings: Option<PropagationSettings>,
    surface_scale: bool,
    surface_settings_changed: bool,
}

impl TerrainCache {
    pub(crate) fn reset(&mut self) {
        self.cancel.fetch_add(1, Ordering::AcqRel);
        self.manager = None;
        self.wake = None;
        self.inputs = None;
        self.target.clear();
        self.coarse.clear();
        self.attempted.clear();
        self.tiles.clear();
        self.footprint.clear();
        self.footprint_frame = None;
        self.retry = None;
        self.reference = false;
        self.surface_settings = None;
        self.surface_scale = false;
        self.surface_settings_changed = false;
        self.display_generation = self.display_generation.wrapping_add(1);
    }

    pub(crate) fn update(
        &mut self,
        frame: &SceneFrame,
        manager: &TerrainManager,
        surface_settings: Option<&PropagationSettings>,
        ctx: &egui::Context,
    ) {
        let inputs = TerrainInputs::capture(manager);
        if self.inputs != Some(inputs)
            || self
                .manager
                .as_ref()
                .is_none_or(|old| !old.same_instance(manager))
        {
            self.reset();
            self.inputs = Some(inputs);
            self.manager = Some(manager.clone());
        }
        if self.surface_settings.as_ref() != surface_settings {
            self.cancel.fetch_add(1, Ordering::AcqRel);
            self.surface_settings = surface_settings.cloned();
            self.surface_settings_changed = true;
            self.attempted.clear();
            self.retry = None;
        }
        if !inputs.configuration.is_multiple_of(2) {
            ctx.request_repaint_after(Duration::from_millis(50));
            return;
        }

        let footprint = if let Some((previous, footprint)) = &self.footprint_frame
            && previous == frame
        {
            *footprint
        } else {
            let footprint = Footprint::from_frame(frame);
            self.footprint_frame = Some((frame.clone(), footprint));
            self.footprint = footprint.split();
            let mut fine_zoom = frame.anchor.zoom.ceil().clamp(1.0, 19.0) as u8;
            let target = loop {
                if let Some(tiles) = footprint.tiles(fine_zoom) {
                    break tiles;
                }
                fine_zoom -= 1;
            };
            if self.target != target {
                self.cancel.fetch_add(1, Ordering::AcqRel);
                self.coarse = footprint
                    .tiles(fine_zoom.saturating_sub(1))
                    .unwrap_or_else(|| target.clone());
                self.target = target;
                self.attempted.clear();
                self.retry = None;
            }
            footprint
        };

        self.worker
            .get_or_insert_with(|| TerrainWorker::start(Arc::clone(&self.cancel), ctx.clone()));
        let generation = self.cancel.load(Ordering::Acquire);
        while let Some(reply) = self
            .worker
            .as_ref()
            .and_then(|worker| worker.replies.try_recv().ok())
        {
            self.accept_reply(reply, generation);
        }
        if self.active {
            return;
        }

        let cold = self.tiles.is_empty() || self.reference;
        let keys = if cold && self.attempted != self.coarse {
            &self.coarse
        } else {
            &self.target
        };
        let version = TerrainVersion::capture(manager, surface_settings.is_some());
        let retry_due = self.retry.is_some_and(|retry| retry <= Instant::now());
        if self.attempted == *keys && self.version == version && !retry_due {
            if let Some(retry) = self.retry {
                ctx.request_repaint_after(retry.saturating_duration_since(Instant::now()));
            }
            return;
        }

        let request = TerrainTileRequest {
            keys: keys.clone(),
            input_generation: generation,
            inputs,
            manager: manager.clone(),
            center: frame.anchor.center,
            footprint: GeoBounds {
                west: footprint.west,
                east: footprint.east,
                south: footprint.south,
                north: footprint.north,
            },
            surface_settings: self.surface_settings.clone(),
            retained: self
                .tiles
                .iter()
                .filter(|tile| !tile.ray_index.is_empty())
                .cloned()
                .collect(),
            retained_surface_version: (!self.surface_settings_changed)
                .then_some(self.version.surface),
            reusable_ground_version: self.surface_settings_changed.then_some(self.version.dem),
            show_reference: self.tiles.is_empty(),
            wake: Arc::clone(self.wake.get_or_insert_with(|| {
                let ctx = ctx.clone();
                Arc::new(move || ctx.request_repaint())
            })),
        };
        if let Some(worker) = &self.worker {
            self.active = worker.requests.try_send(request).is_ok();
        }
    }

    fn accept_reply(&mut self, reply: TerrainReply, generation: usize) {
        match reply {
            TerrainReply::Reference(result_generation, tiles)
                if result_generation == generation =>
            {
                self.tiles = tiles;
                self.reference = true;
                self.display_generation = self.display_generation.wrapping_add(1);
            }
            TerrainReply::Complete(result_generation, keys, batch) => {
                self.active = false;
                if result_generation != generation {
                    return;
                }
                if let Some(batch) = batch {
                    self.tiles = batch.tiles;
                    self.reference = false;
                    self.surface_settings_changed = false;
                    self.display_generation = self.display_generation.wrapping_add(1);
                    self.version = batch.version;
                    self.surface_scale = batch.surface_scale;
                    self.retry = batch.pending.then(|| Instant::now() + PENDING_RETRY);
                }
                self.attempted = keys;
            }
            TerrainReply::Reference(..) => {}
        }
    }

    pub(crate) fn footprint(&self) -> &[RasterBounds] {
        &self.footprint
    }

    #[cfg(test)]
    pub(crate) fn ground_fixture(point: GeoPoint, height: f64) -> Self {
        let key = TileKey {
            x: 1 << 14,
            y: 1 << 14,
            zoom: 15,
        };
        assert!(key.uv(point).is_some());
        Self {
            tiles: vec![Arc::new(TerrainTile::build(
                key,
                vec![Elevation::Land(height); GRID_SIDE * GRID_SIDE].into(),
                &mesh_indices(),
            ))],
            ..Self::default()
        }
    }

    pub(crate) fn tiles(&self) -> &[Arc<TerrainTile>] {
        &self.tiles
    }

    pub(crate) fn generation(&self) -> u64 {
        self.display_generation
    }

    pub(crate) fn status(&self) -> TerrainStatus {
        let ready = self
            .tiles
            .iter()
            .filter(|tile| !tile.ray_index.is_empty())
            .count();
        TerrainStatus {
            ready,
            pending: if self.active || self.retry.is_some() {
                self.target.len()
            } else {
                0
            },
            missing: if self.reference {
                0
            } else {
                self.tiles
                    .iter()
                    .filter(|tile| tile.measured_vertices < GRID_SIDE * GRID_SIDE)
                    .count()
            },
            surface_ready: self.tiles.iter().any(|tile| tile.has_surface),
            surface_scale: self.surface_scale,
        }
    }

    pub(crate) fn elevation(&self, point: GeoPoint) -> Option<f64> {
        self.tiles.iter().find_map(|tile| tile.elevation(point))
    }

    pub(crate) fn ground_elevation(&self, point: GeoPoint) -> Option<f64> {
        self.tiles
            .iter()
            .find_map(|tile| tile.interpolated_elevation(point, false)?.measured())
    }

    pub(crate) fn hit(&self, ray: SceneRay) -> Option<TerrainHit> {
        self.hit_surface(ray, false)
    }

    pub(crate) fn ground_hit(&self, ray: SceneRay) -> Option<TerrainHit> {
        self.hit_surface(ray, true)
    }

    fn hit_surface(&self, ray: SceneRay, bare_earth: bool) -> Option<TerrainHit> {
        let (tile, hit) = self.intersection(ray, bare_earth)?;
        let uv = std::array::from_fn(|axis| {
            hit.face
                .into_iter()
                .zip(hit.barycentric)
                .map(|(index, weight)| grid_uv(index)[axis] * weight)
                .sum()
        });
        Some(TerrainHit {
            point: tile.key.point(uv),
            tile: tile.key,
            uv,
            distance_m: hit.distance_m,
        })
    }

    fn intersection(&self, ray: SceneRay, bare_earth: bool) -> Option<(&TerrainTile, IndexedHit)> {
        let mut nearest = ray.max_distance_m;
        let ray = TerrainRay::new(ray);
        let mut hit = None;
        for tile in &self.tiles {
            if let Some(candidate) = tile.intersect(&ray, nearest, bare_earth) {
                nearest = candidate.distance_m;
                hit = Some((tile.as_ref(), candidate));
            }
        }
        hit
    }

    pub(crate) fn occlusion_distance(&self, ray: SceneRay) -> Option<f64> {
        self.intersection(ray, false).map(|(_, hit)| hit.distance_m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TILE: TileKey = TileKey {
        zoom: 15,
        x: 4113,
        y: 11201,
    };

    fn tile(key: TileKey, elevation: impl Fn(usize, usize) -> Elevation) -> Arc<TerrainTile> {
        let elevations = (0..GRID_SIDE * GRID_SIDE)
            .map(|index| elevation(index % GRID_SIDE, index / GRID_SIDE))
            .collect::<Vec<_>>();
        Arc::new(TerrainTile::build(key, elevations.into(), &mesh_indices()))
    }

    fn nadir_ray(point: GeoPoint) -> SceneRay {
        let origin = geo_to_world(point, 1000.0);
        let ground = geo_to_world(point, 0.0);
        let direction = subtract(ground, origin).map(|distance| distance / 1000.0);
        SceneRay {
            origin,
            direction,
            max_distance_m: 1100.0,
        }
    }

    #[test]
    fn planning_bench_terrain_tile() {
        let patch = crate::performance::planning_probe("terrain", 20, || {
            tile(TILE, |x, y| Elevation::Land(120. + (x + y) as f64))
        });
        assert_eq!(patch.elevations.len(), GRID_SIDE * GRID_SIDE);
        for (index, vertex) in patch.neutral.iter().enumerate() {
            let world = geo_to_world(
                TILE.point(grid_uv(index)),
                patch.elevations[index].visual_height(),
            );
            assert_eq!(
                vertex.position,
                std::array::from_fn(|axis| (world[axis] - patch.origin[axis]) as f32)
            );
        }
    }

    #[test]
    fn lidar_tint_and_visual_height_are_independent_of_navigation_ground() {
        let point = TILE.point([0.51, 0.39]);
        let ray = nadir_ray(point);
        let mut scene = TerrainCache {
            tiles: vec![tile(TILE, |_, _| Elevation::Land(135.0))],
            ..TerrainCache::default()
        };
        let original_height = scene.ground_elevation(point);
        let original_hit = scene.ground_hit(ray).unwrap();
        let count = GRID_SIDE * GRID_SIDE;
        let ground_colors = [
            scene.tiles[0].neutral[0].color,
            scene.tiles[0].textured[0].color,
        ];
        let lidar = TerrainTile::build_with_ground(
            TILE,
            vec![Elevation::Surface(180.0); count].into_boxed_slice(),
            vec![Elevation::Land(135.0); count],
            &mesh_indices(),
        );
        assert_ne!(lidar.neutral[0].color, ground_colors[0]);
        assert_ne!(lidar.textured[0].color, ground_colors[1]);
        scene.tiles = vec![Arc::new(lidar)];
        assert_eq!(scene.ground_elevation(point), original_height);
        let ground_hit = scene.ground_hit(ray).unwrap();
        assert_eq!(ground_hit.point, original_hit.point);
        assert_eq!(ground_hit.distance_m, original_hit.distance_m);
        assert!(
            scene
                .elevation(point)
                .is_some_and(|height| (height - 180.0).abs() < 1e-8)
        );
        let visual = scene.hit(ray).unwrap();
        assert!((ground_hit.distance_m - visual.distance_m - 45.0).abs() < 0.01);
        assert_eq!(scene.occlusion_distance(ray), Some(visual.distance_m));
        assert_eq!(
            retain_elevation(Elevation::Pending, Some(&scene.tiles[0]), point, false).measured(),
            original_height
        );
    }

    #[test]
    fn lidar_without_bare_earth_never_supplies_camera_height() {
        let point = TILE.point([0.5, 0.5]);
        let scene = TerrainCache {
            tiles: vec![tile(TILE, |_, _| Elevation::Surface(180.0))],
            ..TerrainCache::default()
        };
        assert!(scene.ground_elevation(point).is_none());
        assert!(scene.ground_hit(nadir_ray(point)).is_none());
        assert!(scene.hit(nadir_ray(point)).is_some());
    }

    #[test]
    fn patch_budget_excludes_tiles_outside_the_view_but_keeps_crossing_faces() {
        use super::super::camera::{SceneCamera, ViewAnchor};
        use crate::basemap::BaseMap;

        let remote = TileKey {
            x: TILE.x + 8,
            ..TILE
        };
        let tiles = [remote, TILE].map(|key| tile(key, |_, _| Elevation::Land(200.0)));
        let mut camera = SceneCamera::new(ViewAnchor {
            center: TILE.point([0.95, 0.5]),
            zoom: 17.0,
        });
        camera.tilt_deg = 0.0;
        camera.target_elevation_m = 200.0;
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(256.0, 256.0));
        for base in [BaseMap::None, BaseMap::Satellite] {
            for (visible, key) in [(1, TILE), (0, remote)] {
                camera.anchor.center = key.point([0.95, 0.5]);
                let frame = camera.frame(rect, 1.0, [256, 256], 1).unwrap();
                let patches = super::super::imagery::plan_patches(base, &tiles, &frame);
                assert!(!patches.is_empty());
                assert!(patches.iter().all(|patch| patch.terrain == visible));
            }
        }
    }

    #[test]
    fn large_view_requests_finer_imagery_over_the_same_mixed_terrain_faces() {
        use super::super::camera::{SceneCamera, ViewAnchor};
        use crate::basemap::BaseMap;

        let terrain = tile(TILE, |x, _| {
            if x < 16 {
                Elevation::Land(30.0)
            } else {
                Elevation::Unavailable
            }
        });
        let mut camera = SceneCamera::new(ViewAnchor {
            center: TILE.point([0.5, 0.5]),
            zoom: 17.0,
        });
        camera.tilt_deg = 25.0;
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 1000.0));
        let frame = camera.frame(rect, 1.0, [1600, 1000], 1).unwrap();
        let patches =
            super::super::imagery::plan_patches(BaseMap::Road, &[Arc::clone(&terrain)], &frame);
        assert!(patches.iter().any(|patch| patch.key.zoom >= 17));
        let coverage = Arc::new(SceneTexture {
            levels: 1,
            size: [1, 1],
            rgba: Arc::from([255; 4]),
        });
        let faces = |key| {
            terrain
                .meshes(key, None, Some(Arc::clone(&coverage)), 1.0, false)
                .flat_map(|mesh| {
                    let range = mesh.index_range.unwrap();
                    mesh.indices[range.start as usize..range.end as usize]
                        .as_chunks::<3>()
                        .0
                        .iter()
                        .map(|face| (*face, mesh.overlay.is_some()))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        let mut split: Vec<_> = patches.iter().flat_map(|patch| faces(patch.key)).collect();
        let mut whole = faces(TILE);
        split.sort_unstable();
        whole.sort_unstable();
        assert_eq!(split, whole);
    }

    #[test]
    fn a_measured_ridge_intersects_the_rendered_triangle_and_uv() {
        let tile = tile(TILE, |x, _| {
            Elevation::Land(if x == 16 { 220.0 } else { 0.0 })
        });
        let point = TILE.point([0.495, 0.363]);
        let expected_height = tile.elevation(point).unwrap();
        let cache = TerrainCache {
            tiles: vec![tile],
            ..TerrainCache::default()
        };
        let hit = cache.hit(nadir_ray(point)).unwrap();
        assert_eq!(hit.tile, TILE);
        assert!((hit.distance_m - (1000.0 - expected_height)).abs() < 0.2);
        assert!((hit.uv[0] - 0.495).abs() < 0.002);
        assert!((hit.uv[1] - 0.363).abs() < 0.002);
        assert_eq!(hit.point, TILE.point(hit.uv));
    }

    #[test]
    fn zero_water_is_valid_and_unavailable_faces_cannot_supply_height() {
        let mixed = tile(TILE, |x, _| {
            if x < 16 {
                Elevation::Water(0.0)
            } else {
                Elevation::Unavailable
            }
        });
        let wet = TILE.point([0.245, 0.341]);
        let partial = TILE.point([0.49, 0.341]);
        let missing = TILE.point([0.741, 0.341]);
        let cache = TerrainCache {
            tiles: vec![mixed],
            ..TerrainCache::default()
        };
        assert_eq!(cache.elevation(wet), Some(0.0));
        assert!(cache.hit(nadir_ray(wet)).is_some());
        for point in [partial, missing] {
            assert_eq!(cache.elevation(point), None);
            assert!(cache.hit(nadir_ray(point)).is_none());
            assert!(cache.occlusion_distance(nadir_ray(point)).is_none());
        }
        let texture = Arc::new(SceneTexture {
            levels: 1,
            size: [1, 1],
            rgba: Arc::from([255; 4]),
        });
        let draws: Vec<_> = cache.tiles()[0]
            .meshes(TILE, None, Some(texture), 1.0, false)
            .collect();
        assert_eq!(draws.len(), 2);
        assert!(draws[0].overlay.is_some());
        assert!(!draws[0].reference_surface);
        assert!(draws[1].overlay.is_none());
        assert!(draws[1].reference_surface);
        assert_eq!(
            draws.iter().map(|draw| draw.indices.len()).sum::<usize>(),
            mesh_indices().len()
        );
        let ocean = tile(TILE, |_, _| Elevation::AssumedOcean(0.0));
        assert_eq!(ocean.elevation(wet), None);
        assert_eq!(ocean.measured_vertices, 0);
    }

    #[test]
    fn antimeridian_and_parent_child_vertices_share_coordinates() {
        let west = TileKey {
            zoom: 7,
            x: 127,
            y: 42,
        };
        let east = TileKey {
            zoom: 7,
            x: 0,
            y: 42,
        };
        let fine = TileKey {
            zoom: 8,
            x: 0,
            y: 85,
        };
        assert_eq!(west.point([1.0, 0.625]), east.point([0.0, 0.625]));
        assert_eq!(fine.point([0.0, 0.25]), east.point([0.0, 0.625]));
        for (key, point, side) in [
            (west, west.point([1.0, 0.625]), 1.0),
            (east, east.point([0.0, 0.625]), 0.0),
        ] {
            let uv = key.uv(point).unwrap();
            assert!((uv[0] - side).abs() < 1e-12);
            assert!((uv[1] - 0.625).abs() < 1e-12);
        }
        let footprint = Footprint {
            west: 179.96,
            east: 180.04,
            south: 45.0,
            north: 45.01,
        };
        let split = footprint.split();
        assert_eq!(split.len(), 2);
        assert_eq!(split[0].east, 180.0);
        assert_eq!(split[1].west, -180.0);
        let tiles = footprint.tiles(10).unwrap();
        assert!(tiles.iter().any(|key| key.x == 0));
        assert!(tiles.iter().any(|key| key.x == 1023));
    }

    #[test]
    fn a_reset_rejects_late_replies() {
        let fine = tile(TILE, |_, _| Elevation::Pending);
        let mut cache = TerrainCache::default();
        cache.reset();
        cache.accept_reply(TerrainReply::Reference(0, vec![Arc::clone(&fine)]), 1);
        cache.accept_reply(
            TerrainReply::Complete(
                0,
                vec![TILE],
                Some(TerrainBatch {
                    tiles: vec![fine],
                    pending: false,
                    version: TerrainVersion::default(),
                    surface_scale: false,
                }),
            ),
            1,
        );
        assert!(cache.tiles().is_empty());
    }

    #[test]
    fn siblings_can_refine_independently_over_a_measured_parent() {
        let parent = TILE.parent(TILE.zoom - 1);
        let coarse = tile(parent, |_, _| Elevation::Land(120.0));
        let [fine, sibling, ..] = parent.children();
        assert_eq!(
            retain_elevation(
                Elevation::Pending,
                Some(&coarse),
                fine.point([0.5, 0.5]),
                true
            ),
            Elevation::Land(120.0)
        );
        assert_eq!(
            retain_elevation(
                Elevation::Land(200.0),
                Some(&coarse),
                sibling.point([0.5, 0.5]),
                true
            ),
            Elevation::Land(200.0)
        );
        let surface = tile(parent, |_, _| Elevation::Surface(130.0));
        assert_eq!(
            retain_elevation(
                Elevation::Unavailable,
                Some(&surface),
                fine.point([0.5, 0.5]),
                false
            ),
            Elevation::Unavailable
        );
    }

    #[test]
    fn retained_neighbors_agree_at_refined_edges_and_keep_original_gaps() {
        let west = TILE.parent(TILE.zoom - 1);
        let east = TileKey {
            x: west.x + 1,
            ..west
        };
        let terrain = |key| {
            tile(key, |_, y| {
                if y < 16 {
                    Elevation::Land(100.0 + y as f64 * 5.0)
                } else {
                    Elevation::Unavailable
                }
            })
        };
        let a = terrain(west);
        let b = terrain(east);
        for (left, right, fraction, measured) in [
            (1, 0, 0.0, true),
            (1, 0, 0.375, true),
            (1, 0, 1.0, false),
            (3, 2, 0.0, false),
            (3, 2, 0.375, false),
            (3, 2, 1.0, false),
        ] {
            let p = west.children()[left].point([1.0, fraction]);
            let q = east.children()[right].point([0.0, fraction]);
            assert_eq!(p, q);
            let left = retain_elevation(Elevation::Pending, Some(&a), p, true);
            let right = retain_elevation(Elevation::Pending, Some(&b), q, true);
            assert_eq!(left.measured().is_some(), measured);
            assert_eq!(right.measured().is_some(), measured);
            if let (Some(a), Some(b)) = (left.measured(), right.measured()) {
                assert!((a - b).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn stationary_arrival_refreshes_the_scene_and_a_pan_keeps_overlapping_relief() {
        use super::super::camera::{SceneCamera, ViewAnchor};
        use crate::engine::terrain::TerrainManagerConfig;

        let root = tempfile::tempdir().unwrap();
        let manager = TerrainManager::with_config_prepared(
            Some(root.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_gedtm30: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: true,
                downloads_offline: true,
                ..Default::default()
            },
        );
        let mut camera = SceneCamera::new(ViewAnchor {
            center: GeoPoint {
                lat: 47.61,
                lon: -122.33,
            },
            zoom: 13.0,
        });
        camera.tilt_deg = 0.0;
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(160.0, 120.0));
        let frame = camera.frame(rect, 1.0, [160, 120], 1).unwrap();
        let keys = Footprint::from_frame(&frame).tiles(13).unwrap();
        let before = TerrainVersion::capture(&manager, false);
        let mut scene = TerrainCache {
            manager: Some(manager.clone()),
            inputs: Some(TerrainInputs::capture(&manager)),
            target: keys.clone(),
            active: true,
            ..TerrainCache::default()
        };

        let path = root.path().join("legacy_hgt").join("N47W123.hgt");
        std::fs::write(path, [0, 184].repeat(1201 * 1201)).unwrap();
        assert_eq!(
            manager
                .get_elevation_sample_cached_worker(47.61, -122.33)
                .elevation_m,
            184.0
        );
        assert!(TerrainVersion::capture(&manager, false) != before);
        scene.accept_reply(
            TerrainReply::Complete(
                0,
                keys.clone(),
                Some(TerrainBatch {
                    tiles: keys
                        .iter()
                        .map(|&key| tile(key, |_, _| Elevation::Unavailable))
                        .collect(),
                    pending: false,
                    version: before,
                    surface_scale: false,
                }),
            ),
            0,
        );

        let ctx = egui::Context::default();
        let settle = |scene: &mut TerrainCache, frame: &SceneFrame| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                scene.update(frame, &manager, None, &ctx);
                if !scene.active && scene.attempted == scene.target {
                    break;
                }
                assert!(Instant::now() < deadline, "terrain scene did not converge");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        settle(&mut scene, &frame);
        assert!(
            scene
                .elevation(frame.anchor.center)
                .is_some_and(|height| (height - 184.0).abs() < 0.001)
        );

        let (panned, shared) = (1..=25)
            .find_map(|step| {
                camera.anchor.center.lon = frame.anchor.center.lon + f64::from(step) * 0.002;
                let next = camera.frame(rect, 1.0, [160, 120], 2).unwrap();
                let requested = Footprint::from_frame(&next).tiles(13).unwrap();
                if requested == keys {
                    return None;
                }
                let shared = requested.iter().find(|key| keys.contains(key))?;
                Some((next, *shared))
            })
            .unwrap();
        let retained = Arc::clone(
            scene
                .tiles()
                .iter()
                .find(|tile| tile.key == shared)
                .unwrap(),
        );
        scene.update(&panned, &manager, None, &ctx);
        assert!(
            scene
                .tiles()
                .iter()
                .any(|tile| Arc::ptr_eq(tile, &retained))
        );
        settle(&mut scene, &panned);
        assert_eq!(scene.version.dem, manager.terrain_data_version());
        assert!(
            scene
                .tiles()
                .iter()
                .any(|tile| Arc::ptr_eq(tile, &retained)),
            "a settled pan rebuilt a complete overlapping DEM tile"
        );
        assert!(
            scene
                .elevation(shared.point([0.5, 0.5]))
                .is_some_and(|height| (height - 184.0).abs() < 0.001)
        );
    }

    #[test]
    fn local_ray_filters_out_most_measured_triangles() {
        let terrain = tile(TILE, |_, _| Elevation::Land(120.0));
        let point = TILE.point([0.33, 0.36]);
        let ray = nadir_ray(point);
        let prepared = TerrainRay::new(ray);
        assert!(
            terrain
                .intersect(&prepared, ray.max_distance_m, false)
                .is_some()
        );
        let candidates =
            terrain
                .ray_index
                .candidate_count(&prepared, terrain.origin, ray.max_distance_m);
        assert!(candidates <= 128, "{candidates}");
    }

    #[test]
    fn close_up_footprints_follow_elevated_ground_at_local_mesh_resolution() {
        use super::super::camera::{SceneCamera, ViewAnchor};

        let center = GeoPoint {
            lat: 47.5,
            lon: -121.8,
        };
        let mut camera = SceneCamera::new(ViewAnchor { center, zoom: 18.5 });
        camera.target_elevation_m = 950.0;
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1320.0, 1000.0));
        let frame = camera.frame(rect, 1.0, [1320, 1000], 1).unwrap();
        let footprint = Footprint::from_frame(&frame);
        let lower = frame
            .ground_position(rect.center_bottom() - egui::vec2(0.0, 1.0), 950.0)
            .unwrap();
        assert!(footprint.south <= lower.lat && footprint.north >= lower.lat);
        assert!(footprint.west <= lower.lon && footprint.east >= lower.lon);
        assert!(footprint.tiles(16).is_some());
    }
}
