use super::*;
use crate::{
    amateur::HamMarker,
    engine::{
        itm_dsm::{self, GeoBounds},
        landcover::{LandCoverConfig, LandCoverManager},
        propagation::PropagationSettings,
        terrain::{RasterBounds, SceneElevation, TerrainManager},
    },
    graph::{models::NodeType, routing::MeshNetwork},
};

/// Borrow cold-cache readers and snapshots only on the analysis worker.
pub struct Sources<'a> {
    pub terrain: &'a TerrainManager,
    pub land: &'a LandCoverManager,
    pub clutter: &'a LandCoverConfig,
    pub propagation: &'a PropagationSettings,
    pub network: &'a MeshNetwork,
    pub catalog: &'a [HamMarker],
}

fn wrap(lon: f64) -> f64 {
    (lon + 180.).rem_euclid(360.) - 180.
}

impl Sources<'_> {
    pub fn compute(self, options: Options, cancel: &AtomicBool) -> Result<Viewshed, String> {
        self.compute_accelerated(options, cancel, None)
    }

    pub fn compute_accelerated(
        self,
        options: Options,
        cancel: &AtomicBool,
        gpu: Option<&crate::engine::gpu::GpuEngine>,
    ) -> Result<Viewshed, String> {
        check(cancel)?;
        let grid = Grid::new(options)?;
        let (mut surface, mut evidence) = self.sample(options, grid, cancel)?;
        // The shared cold decoder is nonblocking. Retry a busy observer once,
        // without turning an unavailable tile into an implicit download.
        if evidence.pending && surface[surface.len() / 2].is_none() {
            std::thread::sleep(std::time::Duration::from_millis(40));
            check(cancel)?;
            (surface, evidence) = self.sample(options, grid, cancel)?;
            if evidence.pending && surface[surface.len() / 2].is_none() {
                return Err(
                    "Terrain is still loading at the observer. Retry when the map is ready.".into(),
                );
            }
        }
        let rays = Rays::new(options, grid, surface)?;
        let mut result = rays.run_accelerated(cancel, evidence, gpu)?;
        for node in self.network.nodes() {
            check(cancel)?;
            if node.node_type == NodeType::Marker || node.hidden || !node.enabled {
                continue;
            }
            let point = GeoPoint {
                lat: node.lat,
                lon: node.lon,
            };
            if let Some(mut label) = rays.label(point, false, |extra| {
                self.network
                    .resolve_node(node.id)
                    .map(|radio| radio.height_agl_over(extra))
            }) {
                if result.labels.len() >= MAX_LABELS {
                    result.evidence.labels_truncated = true;
                    break;
                }
                label.name = node.active_name().chars().take(80).collect();
                result.labels.push(label);
            }
        }
        for marker in self.catalog {
            check(cancel)?;
            // A cluster centroid is not a station. Use only a single geocoded license.
            let Some(license) = &marker.single else {
                continue;
            };
            let point = GeoPoint {
                lat: marker.lat,
                lon: marker.lon,
            };
            if let Some(mut label) = rays.label(point, true, |_| Some(options.target_m)) {
                if result.labels.len() >= MAX_LABELS {
                    result.evidence.labels_truncated = true;
                    break;
                }
                label.name = license.callsign.chars().take(32).collect();
                result.labels.push(label);
            }
        }
        result.labels.sort_by(|a, b| {
            a.bearing_deg
                .total_cmp(&b.bearing_deg)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(result)
    }

    fn sample(
        &self,
        options: Options,
        grid: Grid,
        cancel: &AtomicBool,
    ) -> Result<(Vec<Option<Surface>>, Evidence), String> {
        let bounds = GeoBounds {
            west: wrap(grid.west),
            east: wrap(grid.east()),
            north: grid.north,
            south: grid.south(),
        };
        let stopped = || cancel.load(Ordering::Relaxed);
        let overlays = if options.lidar {
            itm_dsm::load_cached_display_overlays_for_bounds_with_settings(
                bounds,
                self.propagation,
                || !stopped(),
            )
            .ok_or("Viewshed canceled.")?
        } else {
            Vec::new()
        };
        let mut clutter = self.clutter.clone();
        clutter.enabled = options.land_cover;
        let mut covers = Vec::new();
        if options.land_cover {
            let mut load = |west, east| -> Result<(), String> {
                let area = RasterBounds {
                    west,
                    east,
                    north: bounds.north,
                    south: bounds.south,
                };
                covers.push(
                    self.land
                        .overlay_snapshot(area, &stopped)
                        .ok_or("Viewshed canceled.")?,
                );
                Ok(())
            };
            if bounds.west > bounds.east {
                load(bounds.west, 180.)?;
                load(-180., bounds.east)?;
            } else {
                load(bounds.west, bounds.east)?;
            }
        }
        let mut terrain = self.terrain.scene_sampler(grid.step_m);
        let mut evidence = Evidence::default();
        let mut surface = Vec::with_capacity(grid.side * grid.side);
        for row in 0..grid.side {
            for col in 0..grid.side {
                if col % 16 == 0 {
                    check(cancel)?;
                }
                let GeoPoint { lat, lon } = grid.point(col, row);
                // Sea-level guesses and missing cached tiles cannot establish visibility.
                let ground = match terrain.sample_site(lat, lon) {
                    SceneElevation::Measured(z) if z.is_finite() => z,
                    _ => {
                        surface.push(None);
                        continue;
                    }
                };
                evidence.ground_cells += 1;
                let valid = |h: &f64| h.is_finite() && *h >= 0.;
                let measured = overlays
                    .iter()
                    .find_map(|s| s.obstruction_height_m(lat, lon).filter(valid));
                let extra = if let Some(height) = measured {
                    evidence.lidar_cells += 1;
                    height
                } else if !terrain.last_from_glo()
                    && let Some(height) = self
                        .propagation
                        .point_buildings
                        .as_ref()
                        .and_then(|s| s.height(lat, lon))
                {
                    evidence.building_cells += 1;
                    height
                } else if let Some(class) =
                    covers.iter().map(|c| c.sample(lat, lon)).find(|&v| v != 0)
                {
                    let height = clutter.clutter_height(class);
                    if !valid(&height) {
                        return Err("Invalid land-cover clutter height.".into());
                    }
                    evidence.clutter_cells += 1;
                    height
                } else {
                    0.
                };
                surface.push(Some(Surface { ground, extra }));
            }
        }
        evidence.pending = terrain.has_pending();
        Ok((surface, evidence))
    }
}

impl Rays {
    pub(super) fn label(
        &self,
        point: GeoPoint,
        catalog: bool,
        height: impl FnOnce(f64) -> Option<f64>,
    ) -> Option<Label> {
        let origin = self.options.observer;
        let x = wrap(point.lon - origin.lon) / self.grid.dlon;
        let y = (origin.lat - point.lat) / self.grid.dlat;
        let radius = self.options.radius_cells as f64;
        let distance_m = x.hypot(y) * self.grid.step_m;
        if !distance_m.is_finite() || distance_m > self.options.radius_m || distance_m < 0.01 {
            return None;
        }
        let row = (radius + y).round() as usize;
        let col = (radius + x).round() as usize;
        let surface = self
            .surface
            .get(row * self.grid.side + col)
            .copied()
            .flatten()?;
        let height = height(surface.extra)?;
        if !height.is_finite()
            || self.visibility(x, y, Some(surface), height) != Visibility::Visible
        {
            return None;
        }
        let bearing_deg = x.atan2(-y).to_degrees().rem_euclid(360.);
        let angle_deg = self
            .slope(surface.ground + height, distance_m)
            .atan()
            .to_degrees();
        Some(Label {
            name: String::new(),
            bearing_deg,
            angle_deg,
            distance_m,
            catalog,
        })
    }
}
