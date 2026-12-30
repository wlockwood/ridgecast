//! Single-observer viewshed and panorama on a bounded local east/north grid.
//! Sampling and ray traversal are worker-only and never acquire remote data.
use crate::engine::terrain::GeoPoint;
use std::sync::atomic::{AtomicBool, Ordering};

mod export;
mod sample;
pub use export::Format;
pub use sample::Sources;

const EARTH_M: f64 = 6_371_000.;
const HORIZON_BINS: usize = 720;
const MAX_LABELS: usize = 2_000;

/// Heights are measured above bare ground. A missing k-factor requests flat Earth.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Options {
    pub observer: GeoPoint,
    pub observer_m: f64,
    pub target_m: f64,
    pub radius_m: f64,
    pub radius_cells: usize,
    pub k: Option<f64>,
    pub land_cover: bool,
    pub lidar: bool,
}

impl Options {
    pub fn at(observer: GeoPoint) -> Self {
        Self {
            observer,
            observer_m: 10.,
            target_m: 1.5,
            radius_m: 10_000.,
            radius_cells: 128,
            k: Some(4. / 3.),
            land_cover: false,
            lidar: false,
        }
    }

    fn validate(self) -> Result<(), String> {
        if !(-84.0..=84.).contains(&self.observer.lat)
            || !(-180.0..=180.).contains(&self.observer.lon)
            || !(100.0..=50_000.).contains(&self.radius_m)
            || !(16..=256).contains(&self.radius_cells)
            || ![self.observer_m, self.target_m]
                .into_iter()
                .all(|h| (0.0..=10_000.).contains(&h))
            || self.k.is_some_and(|k| !(0.25..=10.).contains(&k))
        {
            return Err("Choose a location within 84° of the equator, a 0.1–50 km radius, 16–256 cells per radius, heights from 0 to 10,000 m and a k-factor from 0.25 to 10.".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Visibility {
    Outside = 0,
    Unknown = 1,
    Hidden = 2,
    Visible = 3,
}

impl Visibility {
    pub fn rgba(self) -> [u8; 4] {
        match self {
            Self::Outside => [0; 4],
            Self::Unknown => [135, 140, 155, 115],
            Self::Hidden => [174, 64, 107, 145],
            Self::Visible => [25, 201, 154, 172],
        }
    }
}

#[derive(Debug)]
pub struct Label {
    pub name: String,
    pub bearing_deg: f64,
    pub angle_deg: f64,
    pub distance_m: f64,
    pub catalog: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Grid {
    pub side: usize,
    /// Outer pixel edges. Longitudes are continuous across the date line.
    pub west: f64,
    pub north: f64,
    pub dlon: f64,
    pub dlat: f64,
    pub step_m: f64,
}

impl Grid {
    fn new(options: Options) -> Result<Self, String> {
        options.validate()?;
        let side = 2 * options.radius_cells + 1;
        let step_m = options.radius_m / options.radius_cells as f64;
        // Geographic pixels are square in the observer's local metric plane.
        let dlat = (step_m / EARTH_M).to_degrees();
        let dlon = dlat / options.observer.lat.to_radians().cos();
        let half = side as f64 * 0.5;
        Ok(Self {
            side,
            step_m,
            dlon,
            dlat,
            west: options.observer.lon - half * dlon,
            north: options.observer.lat + half * dlat,
        })
    }
    pub fn east(self) -> f64 {
        self.west + self.side as f64 * self.dlon
    }
    pub fn south(self) -> f64 {
        self.north - self.side as f64 * self.dlat
    }

    pub fn point(self, x: usize, y: usize) -> GeoPoint {
        GeoPoint {
            lat: self.north - (y as f64 + 0.5) * self.dlat,
            lon: (self.west + (x as f64 + 0.5) * self.dlon + 180.).rem_euclid(360.) - 180.,
        }
    }
}

#[derive(Default, Debug)]
pub struct Evidence {
    pub ground_cells: usize,
    pub lidar_cells: usize,
    pub building_cells: usize,
    pub clutter_cells: usize,
    pub labels_truncated: bool,
    pub pending: bool,
}

pub struct Viewshed {
    pub options: Options,
    pub grid: Grid,
    pub cells: Vec<Visibility>,
    /// Half-degree bins clockwise from north. Missing rays stay separate.
    pub horizon_deg: Vec<Option<f64>>,
    pub labels: Vec<Label>,
    pub evidence: Evidence,
    pub observer_ground_m: f64,
}

#[derive(Clone, Copy)]
struct Surface {
    ground: f64,
    extra: f64,
}

struct Rays {
    options: Options,
    grid: Grid,
    surface: Vec<Option<Surface>>,
    eye: f64,
    curvature: f64,
}

fn check(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Viewshed canceled.".into())
    } else {
        Ok(())
    }
}

impl Rays {
    fn new(options: Options, grid: Grid, surface: Vec<Option<Surface>>) -> Result<Self, String> {
        let eye = surface[grid.side * grid.side / 2]
            .ok_or("No measured ground at the observer. Load terrain here and try again.")?
            .ground
            + options.observer_m;
        // Effective-Earth correction relative to the observer tangent plane:
        // subtract d²/(2kR) before dividing by the horizontal distance d.
        let curvature = options.k.map_or(0., |k| 0.5 / (EARTH_M * k));
        Ok(Self {
            options,
            grid,
            surface,
            eye,
            curvature,
        })
    }

    fn slope(&self, height: f64, distance: f64) -> f64 {
        (height - self.eye) / distance - distance * self.curvature
    }

    /// Traverse one sample per cell along the dominant axis. The target cell
    /// is excluded when testing a receiver, included when finding the skyline.
    fn skyline(&self, x: f64, y: f64, include_end: bool) -> Option<f64> {
        let n = x.abs().max(y.abs()).round() as usize;
        let mut maximum = f64::NEG_INFINITY;
        if n == 0 {
            return Some(maximum);
        }
        let dx = x / n as f64;
        let dy = y / n as f64;
        let step = dx.hypot(dy) * self.grid.step_m;
        let origin = self.options.radius_cells as f64;
        let end = if include_end { n } else { n - 1 };
        for j in 1..=end {
            let col = (origin + dx * j as f64).round() as usize;
            let row = (origin + dy * j as f64).round() as usize;
            let sample = self.surface[row * self.grid.side + col]?;
            maximum = maximum.max(self.slope(sample.ground + sample.extra, step * j as f64));
        }
        Some(maximum)
    }

    fn visibility(&self, x: f64, y: f64, ground: Option<Surface>, height: f64) -> Visibility {
        let radius = x.hypot(y);
        if radius > self.options.radius_cells as f64 {
            return Visibility::Outside;
        }
        let Some(target) = ground else {
            return Visibility::Unknown;
        };
        let distance = radius * self.grid.step_m;
        if distance == 0. {
            return Visibility::Visible;
        }
        let Some(maximum) = self.skyline(x, y, false) else {
            return Visibility::Unknown;
        };
        if self.slope(target.ground + height, distance) >= maximum {
            Visibility::Visible
        } else {
            Visibility::Hidden
        }
    }

    #[cfg(test)]
    fn run(&self, cancel: &AtomicBool, evidence: Evidence) -> Result<Viewshed, String> {
        self.run_accelerated(cancel, evidence, None)
    }

    fn gpu_cells(
        &self,
        gpu: &crate::engine::gpu::GpuEngine,
        cancel: &AtomicBool,
    ) -> Option<Vec<Visibility>> {
        let side = self.grid.side;
        let mut heights = Vec::with_capacity(self.surface.len());
        for row in self.surface.chunks(side) {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            for sample in row {
                heights.push(sample.map_or([0.; 4], |s| {
                    [
                        (s.ground + self.options.target_m - self.eye) as f32,
                        (s.ground + s.extra - self.eye) as f32,
                        1.,
                        0.,
                    ]
                }));
            }
        }
        let raw = gpu.viewshed(side, self.grid.step_m, self.curvature, &heights)?;
        if raw.len() != heights.len() {
            return None;
        }
        let center = self.options.radius_cells as f64;
        let mut cells = Vec::with_capacity(raw.len());
        for (i, v) in raw.into_iter().enumerate() {
            if i.is_multiple_of(side) && cancel.load(Ordering::Relaxed) {
                return None;
            }
            cells.push(match v {
                0. => Visibility::Outside,
                1. => Visibility::Unknown,
                2. => Visibility::Hidden,
                3. => Visibility::Visible,
                4. => self.visibility(
                    (i % side) as f64 - center,
                    (i / side) as f64 - center,
                    self.surface[i],
                    self.options.target_m,
                ),
                _ => return None,
            });
        }
        Some(cells)
    }

    fn run_accelerated(
        &self,
        cancel: &AtomicBool,
        evidence: Evidence,
        gpu: Option<&crate::engine::gpu::GpuEngine>,
    ) -> Result<Viewshed, String> {
        check(cancel)?;
        let radius = self.options.radius_cells as f64;
        let cells = if let Some(cells) =
            gpu.and_then(|g| crate::engine::site_fast::try_backend(|| self.gpu_cells(g, cancel)))
        {
            cells
        } else {
            check(cancel)?;
            let side = self.grid.side;

            use rayon::prelude::*;
            // Independent targets only read the sampled surface. Keeping rows in
            // grid order preserves the GeoTIFF layout and the exact ray arithmetic.
            let mut cells = vec![Visibility::Unknown; side * side];
            cells
                .par_chunks_mut(side)
                .with_min_len(8)
                .enumerate()
                .try_for_each(|(row, line)| -> Result<(), String> {
                    check(cancel)?;
                    for (col, cell) in line.iter_mut().enumerate() {
                        *cell = self.visibility(
                            col as f64 - radius,
                            row as f64 - radius,
                            self.surface[row * side + col],
                            self.options.target_m,
                        );
                    }
                    Ok(())
                })?;
            cells
        };
        let mut horizon_deg = Vec::with_capacity(HORIZON_BINS);
        for bin in 0..HORIZON_BINS {
            check(cancel)?;
            let angle = std::f64::consts::TAU * bin as f64 / HORIZON_BINS as f64;
            let slope = self.skyline(radius * angle.sin(), -radius * angle.cos(), true);
            horizon_deg.push(slope.map(|s| s.atan().to_degrees()));
        }
        Ok(Viewshed {
            grid: self.grid,
            options: self.options,
            cells,
            horizon_deg,
            evidence,
            labels: Vec::new(),
            observer_ground_m: self.eye - self.options.observer_m,
        })
    }
}

#[cfg(test)]
mod tests;
