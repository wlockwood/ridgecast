//! Explicit task sampling requirements and disk-only readiness; call on bounded workers.
use crate::{
    engine::{
        landcover::LandCoverManager,
        population::PopulationManager,
        terrain::{ElevationSource, RasterBounds, TerrainManager},
    },
    export_job::ExportControl,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
/// A WGS84 position in decimal degrees.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Point {
    pub lat: f64,
    pub lon: f64,
}
/// The ground a task will sample; `plan` turns it into probe points. Distances are metres.
/// `resolution_m` is the grid spacing, and Site Finder `refinement` halves it that many times.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "task", rename_all = "snake_case")]
pub enum Geometry {
    Links {
        pairs: Vec<[Point; 2]>,
        spacing_m: f64,
    },
    Coverage {
        centers: Vec<Point>,
        range_m: f64,
        /// Optional frozen radius per center. An empty list uses the shared range.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        source_ranges_m: Vec<f64>,
        resolution_m: f64,
    },
    SiteFinder {
        bounds: RasterBounds,
        range_m: f64,
        resolution_m: f64,
        refinement: u8,
    },
}
pub const MAX_PLAN_PROBES: usize = 50_000;
pub const MAX_PREPARE_TILES: usize = 512;
pub const MAX_POPULATION_COUNTRIES: usize = 16;
pub const ESTIMATED_TERRAIN_TILE_BYTES: u64 = 32 * 1024 * 1024;
pub const ESTIMATED_LANDCOVER_TILE_BYTES: u64 = 16 * 1024 * 1024;

/// What an offline task needs on disk: its geometry plus which optional datasets it uses.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Requirements {
    pub geometry: Geometry,
    pub land_cover: bool,
    pub population: bool,
    pub ambient_noise: bool,
    pub measured_surfaces: bool,
    /// The selected Site Finder run excludes cells classified as fully water.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub site_water_classification: bool,
    /// Inclusive `[min, max]` basemap zooms; basemap readiness can only be reported as
    /// unsupported (see `check_inner`).
    pub basemap_zooms: Option<[u8; 2]>,
    /// Cap on sampled probe points (1..=50000); beyond it the report is marked capped.
    pub max_probes: usize,
}
impl Default for Requirements {
    fn default() -> Self {
        Self {
            geometry: Geometry::SiteFinder {
                bounds: RasterBounds {
                    west: 0.,
                    east: 0.01,
                    south: 0.,
                    north: 0.01,
                },
                range_m: 0.,
                resolution_m: 100.,
                refinement: 0,
            },
            land_cover: true,
            population: false,
            ambient_noise: false,
            measured_surfaces: false,
            site_water_classification: false,
            basemap_zooms: None,
            max_probes: 10000,
        }
    }
}
/// Readiness of one dataset. `Capped` means the probe or tile cap hid part of the area, so
/// readiness is unknown; `Unsupported` means readiness cannot be established at all (source
/// disabled, or not checkable from disk).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ready,
    Missing,
    Partial,
    Unsupported,
    Capped,
}
/// One dataset's row in a `Report`: how many of the probes found valid cached data, how many
/// source files are missing, and a rough download size.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DataReadiness {
    pub dataset: String,
    pub status: Status,
    pub valid_probes: usize,
    pub requested_probes: usize,
    pub missing_files: Option<usize>,
    /// Rough estimate from a fixed per-file size, not a measured download size.
    pub estimated_prepare_bytes: Option<u64>,
    pub note: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}
/// Disk-only readiness for a task. `requirements_sha256` hashes the serialized requirements so
/// a later `prepare` can be matched to the report it came from.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Report {
    pub requirements: Requirements,
    /// Union of the per-geometry extents the probes cover.
    pub bounds: RasterBounds,
    pub requirements_sha256: String,
    pub rows: Vec<DataReadiness>,
    pub ready: bool,
    pub capped: bool,
    /// Always true: readiness comes from the cached source data itself.
    pub checked_source_data: bool,
    /// Always false: cached RF calculation results never count as readiness.
    pub calculation_cache_reuse: bool,
}
impl Requirements {
    /// Validates the geometry and expands it into probe points, returning the union bounds, the
    /// probes (at most `max_probes`), and whether the cap dropped any. `Err` for invalid
    /// coordinates, sizes, or dateline-crossing extents, or if `control` is cancelled.
    pub fn plan(
        &self,
        control: &ExportControl,
    ) -> Result<(RasterBounds, Vec<Point>, bool), String> {
        if !(1..=MAX_PLAN_PROBES).contains(&self.max_probes) {
            return Err(format!("max_probes must be 1..={MAX_PLAN_PROBES}"));
        }
        let mut probes = Vec::new();
        let capped = std::cell::Cell::new(false);
        let mut add = |p: Point| -> Result<(), String> {
            control.check()?;
            if !p.lat.is_finite()
                || !p.lon.is_finite()
                || !(-90.0..=90.0).contains(&p.lat)
                || !(-180.0..=180.0).contains(&p.lon)
            {
                return Err("Task coordinate is outside WGS84 bounds.".into());
            }
            if probes.len() < self.max_probes {
                probes.push(p);
            } else {
                capped.set(true);
            }
            Ok(())
        };
        let mut areas = Vec::new();
        let valid_point = |p: &Point| {
            p.lat.is_finite()
                && p.lon.is_finite()
                && (-90.0..=90.0).contains(&p.lat)
                && (-180.0..=180.0).contains(&p.lon)
        };
        match &self.geometry {
            Geometry::Links { pairs, spacing_m } => {
                if pairs.is_empty()
                    || pairs.len() > 256
                    || !spacing_m.is_finite()
                    || *spacing_m < 1.
                {
                    return Err(
                        "Select 1..256 link pairs and a spacing of at least 1 metre.".into(),
                    );
                }
                for pair in pairs {
                    if pair.iter().any(|p| !valid_point(p)) {
                        return Err("Task coordinate is outside WGS84 bounds.".into());
                    }
                    if (pair[0].lon - pair[1].lon).abs() > 180. {
                        return Err(
                            "Offline link tasks cannot cross the dateline; split the request."
                                .into(),
                        );
                    }
                    let n = (crate::engine::terrain::haversine_distance_m(
                        pair[0].lat,
                        pair[0].lon,
                        pair[1].lat,
                        pair[1].lon,
                    ) / spacing_m)
                        .ceil()
                        .max(1.) as usize;
                    if n > self.max_probes {
                        capped.set(true);
                    }
                    for i in 0..=n.min(self.max_probes) {
                        let t = i as f64 / n as f64;
                        add(Point {
                            lat: pair[0].lat + (pair[1].lat - pair[0].lat) * t,
                            lon: pair[0].lon + (pair[1].lon - pair[0].lon) * t,
                        })?;
                    }
                    areas.push(RasterBounds {
                        west: pair[0].lon.min(pair[1].lon),
                        east: pair[0].lon.max(pair[1].lon),
                        south: pair[0].lat.min(pair[1].lat),
                        north: pair[0].lat.max(pair[1].lat),
                    });
                }
            }
            Geometry::Coverage {
                centers,
                range_m,
                source_ranges_m,
                resolution_m,
            } => {
                if centers.is_empty()
                    || centers.len() > 256
                    || !range_m.is_finite()
                    || *range_m <= 0.
                    || !resolution_m.is_finite()
                    || *resolution_m < 1.
                    || (!source_ranges_m.is_empty() && source_ranges_m.len() != centers.len())
                    || source_ranges_m
                        .iter()
                        .any(|range| !range.is_finite() || *range <= 0.0)
                {
                    return Err(
                        "Coverage needs 1..256 centers, positive range and resolution >=1 metre."
                            .into(),
                    );
                }
                for (index, p) in centers.iter().enumerate() {
                    if !valid_point(p) {
                        return Err("Task coordinate is outside WGS84 bounds.".into());
                    }
                    let range = source_ranges_m.get(index).copied().unwrap_or(*range_m);
                    let b = crate::headless::Bounds::around(p.lat, p.lon, range);
                    areas.push(RasterBounds {
                        west: b.min_lon.max(-180.),
                        east: b.max_lon.min(180.),
                        south: b.min_lat,
                        north: b.max_lat,
                    });
                }
            }
            Geometry::SiteFinder {
                bounds,
                range_m,
                resolution_m,
                refinement,
            } => {
                if !range_m.is_finite()
                    || *range_m < 0.
                    || !resolution_m.is_finite()
                    || *resolution_m < 1.
                    || *refinement > 8
                {
                    return Err("Invalid Site Finder range/resolution/refinement.".into());
                }
                areas.push(crate::site_finder_population::evaluation_bounds(
                    (bounds.west, bounds.south, bounds.east, bounds.north),
                    None,
                    *range_m,
                ));
            }
        }
        let spacing = match &self.geometry {
            Geometry::Links { .. } => None,
            Geometry::Coverage { resolution_m, .. } => Some(*resolution_m),
            Geometry::SiteFinder {
                resolution_m,
                refinement,
                ..
            } => Some(*resolution_m / 2f64.powi(*refinement as i32)),
        };
        if let Some(spacing) = spacing {
            for b in &areas {
                if ![b.west, b.east, b.south, b.north]
                    .iter()
                    .all(|v| v.is_finite())
                    || b.west >= b.east
                    || b.south >= b.north
                    || b.west < -180.
                    || b.east > 180.
                    || b.south < -90.
                    || b.north > 90.
                {
                    return Err(
                        "Task extent must lie inside WGS84 bounds without crossing the dateline."
                            .into(),
                    );
                }
                // About 111,320 m per degree; longitude spacing shrinks by cos(mid-latitude).
                let ny = ((b.north - b.south) * 111320. / spacing).ceil().max(1.) as usize;
                let nx = ((b.east - b.west)
                    * 111320.
                    * ((b.north + b.south) * 0.5).to_radians().cos().abs()
                    / spacing)
                    .ceil()
                    .max(1.) as usize;
                let count = (nx as u64 + 1).saturating_mul(ny as u64 + 1);
                if count > self.max_probes as u64 {
                    capped.set(true);
                }
                for i in 0..count.min(self.max_probes as u64) {
                    let x = i % (nx as u64 + 1);
                    let y = i / (nx as u64 + 1);
                    add(Point {
                        lat: b.south + (b.north - b.south) * y as f64 / ny as f64,
                        lon: b.west + (b.east - b.west) * x as f64 / nx as f64,
                    })?;
                }
            }
        }
        let first = *areas.first().ok_or("No task bounds")?;
        let bounds = areas.iter().fold(first, |a, b| RasterBounds {
            west: a.west.min(b.west),
            east: a.east.max(b.east),
            south: a.south.min(b.south),
            north: a.north.max(b.north),
        });
        Ok((bounds, probes, capped.get()))
    }
}
/// Builds a row: `Capped` wins, then all-valid is `Ready`, none-valid `Missing`, else `Partial`.
fn row(name: &str, valid: usize, total: usize, capped: bool, note: &str) -> DataReadiness {
    DataReadiness {
        dataset: name.into(),
        status: if capped {
            Status::Capped
        } else if valid == total {
            Status::Ready
        } else if valid == 0 {
            Status::Missing
        } else {
            Status::Partial
        },
        valid_probes: valid,
        requested_probes: total,
        missing_files: None,
        estimated_prepare_bytes: None,
        note: note.into(),
        optional: false,
    }
}
/// Reports whether the data a task needs is already on disk, without any network access.
/// Blocking disk work: run on a bounded worker. Cancellation via `control` returns `Err`.
pub fn check(
    request: &Requirements,
    terrain: &TerrainManager,
    cover: &LandCoverManager,
    population: &PopulationManager,
    control: &ExportControl,
) -> Result<Report, String> {
    crate::engine::download_tracker::with_task_cancellation(control.flag.clone(), || {
        let result = check_inner(request, terrain, cover, population, control);
        control.check()?;
        result
    })
}
fn check_inner(
    request: &Requirements,
    terrain: &TerrainManager,
    cover: &LandCoverManager,
    population: &PopulationManager,
    control: &ExportControl,
) -> Result<Report, String> {
    let (bounds, probes, capped) = request.plan(control)?;
    terrain.restore_local_sources(control);
    let _ = crate::engine::local_raster::restore_surfaces(
        &crate::engine::propagation::settings()
            .itm_dsm
            .local_surfaces,
        control,
    );
    if request.measured_surfaces {
        match &request.geometry {
            Geometry::Links { pairs, .. } => {
                for (i, pair) in pairs.iter().enumerate() {
                    control.check()?;
                    crate::engine::itm_dsm::restore_cached_link(
                        &surface_site(pair[0], i * 2),
                        &surface_site(pair[1], i * 2 + 1),
                    );
                }
            }
            Geometry::Coverage { centers, .. } => {
                for (i, p) in centers.iter().take(16).enumerate() {
                    control.check()?;
                    crate::engine::itm_dsm::restore_cached_node_blob(&surface_site(*p, i), cover);
                }
            }
            Geometry::SiteFinder { .. } => {
                for (i, p) in probes.iter().take(16).enumerate() {
                    control.check()?;
                    crate::engine::itm_dsm::restore_cached_node_blob(&surface_site(*p, i), cover);
                }
            }
        }
    }
    let countries = crate::engine::population::country_codes_for_bounds(&bounds);
    for country in countries.iter().take(16) {
        control.check()?;
        population.load_cached_country(country);
    }
    let mut dem = 0;
    let mut land = 0;
    let mut pop = 0;
    let mut surface = 0;
    for p in &probes {
        control.check()?;
        if terrain
            .get_elevation_sample_cached_worker(p.lat, p.lon)
            .source
            != ElevationSource::Fallback
        {
            dem += 1;
        }
        if request.land_cover || request.ambient_noise {
            cover.load_cached_tile_for_point(p.lat, p.lon);
            if cover
                .categorical_sample(p.lat, p.lon)
                .is_some_and(|v| v.mapped_class.is_some())
            {
                land += 1;
            }
        }
        if (request.population || request.ambient_noise)
            && population
                .population_density_in_circle(p.lat, p.lon, 25.)
                .is_some()
        {
            pop += 1;
        }
        if request.measured_surfaces
            && crate::engine::itm_dsm::cached_surface_at(p.lat, p.lon).is_some()
        {
            surface += 1;
        }
    }
    // Estimated sizes below (32 MiB per terrain tile, 16 MiB per land-cover tile) are rough
    // planning figures, not measured downloads.
    let mut rows = vec![row(
        "terrain",
        dem,
        probes.len(),
        capped,
        "Valid sampled source elevations; fallback/NoData is missing. Existing RF calculation caches do not establish source readiness.",
    )];
    let terrain_config = terrain.config();
    if !terrain_config.enable_3dep
        && !terrain_config.enable_3dep_s3_mirror
        && !terrain_config.enable_glo30
        && !terrain_config.enable_legacy_skadi_fallback
        && !terrain_config.local_dem_sources.iter().any(|s| s.enabled)
    {
        rows[0].status = Status::Unsupported;
        rows[0].note="All terrain sources are disabled; constant fallback elevation cannot establish task readiness.".into();
    }
    let (missing, tile_cap) = terrain.count_area_missing_tiles(bounds);
    rows[0].missing_files = Some(missing);
    rows[0].estimated_prepare_bytes = Some(missing as u64 * ESTIMATED_TERRAIN_TILE_BYTES);
    if tile_cap && dem < probes.len() {
        rows[0].status = Status::Capped;
    }
    if request.land_cover || request.ambient_noise {
        let mut r = row(
            "categorical_land_cover",
            land,
            probes.len(),
            capped,
            "NLCD has priority; registered WorldCover crops retain unknown/NoData. No WMS/catalog calls occur during inspection.",
        );
        let (n, cap) = cover.count_area_missing_tiles(bounds);
        r.missing_files = Some(n);
        r.estimated_prepare_bytes = Some(n as u64 * ESTIMATED_LANDCOVER_TILE_BYTES);
        if cap && land < probes.len() {
            r.status = Status::Capped;
        }
        rows.push(r);
    }
    if request.population || request.ambient_noise {
        let mut r = row(
            "population",
            pop,
            probes.len(),
            capped || countries.len() > MAX_POPULATION_COUNTRIES,
            "Constrained country rasters are restored from disk and sampled; bounding rectangles alone are insufficient. Storage depends on country products.",
        );
        if countries.is_empty() && pop == 0 {
            r.status = Status::Unsupported;
        }
        rows.push(r);
    }
    if request.measured_surfaces {
        let needs_capped_public = surface < probes.len()
            && match &request.geometry {
                Geometry::Links { .. } => false,
                Geometry::Coverage { centers, .. } => centers.len() > 16,
                Geometry::SiteFinder { .. } => probes.len() > 16,
            };
        let mut r = row(
            "measured_surfaces",
            surface,
            probes.len(),
            capped || needs_capped_public,
            "Only prepared local/public surfaces are checked; this does not promise global LiDAR. Public scan/blob preparation is bounded to 16 sites; narrow capped tasks. Missing survey pixels keep categorical fallback.",
        );
        let settings = crate::engine::propagation::settings();
        let active = settings.model == crate::engine::propagation::PropagationModel::ItmLongleyRice
            && match &request.geometry {
                Geometry::Links { .. } => settings.itm_dsm.link_corridors,
                _ => settings.itm_dsm.land_cover_blobs,
            };
        if !active {
            r.status = Status::Unsupported;
            r.note = "Measured surface treatment is disabled for this task's model/scope; enable ITM corridor/blob treatment before preparation.".into();
        }
        rows.push(r);
    }
    if request.site_water_classification {
        let mut water = row(
            "site_water_classification",
            0,
            0,
            false,
            "Site Finder uses its available vector water and categorical land-cover sources to exclude fully water cells. This inspection does not verify vector water coverage or classification of individual cells.",
        );
        water.status = Status::Unsupported;
        water.optional = true;
        rows.push(water);
    }
    if let Some(zooms) = request.basemap_zooms {
        if zooms[0] > zooms[1] || zooms[1] > 19 {
            return Err("Basemap zoom range must be ordered within 0..19.".into());
        }
        let mut basemap = row(
            "basemap",
            0,
            0,
            false,
            &format!(
                "Exact background tile readiness for zooms {}..{} cannot be checked here.",
                zooms[0], zooms[1]
            ),
        );
        basemap.status = Status::Unsupported;
        basemap.optional = true;
        rows.push(basemap);
    }
    let ready = rows
        .iter()
        .filter(|row| !row.optional)
        .all(|row| row.status == Status::Ready);
    let capped = capped
        || rows
            .iter()
            .any(|row| !row.optional && row.status == Status::Capped);
    let bytes = serde_json::to_vec(request).map_err(|e| e.to_string())?;
    use sha2::Digest;
    let requirements_sha256 = format!("{:x}", sha2::Sha256::digest(bytes));
    Ok(Report {
        requirements: request.clone(),
        bounds,
        requirements_sha256,
        rows,
        ready,
        capped,
        checked_source_data: true,
        calculation_cache_reuse: false,
    })
}
/// Explicit preparation visits only bounded task probes and selected source dependencies.
///
/// Downloads missing data (blocking, network; bounded worker only) and then returns a fresh
/// `check` report. Refuses to start when Work Offline is on, the plan is capped, or more than 512
/// terrain tiles are missing, so a task cannot trigger an unbounded download.
pub fn prepare(
    request: &Requirements,
    terrain: &Arc<TerrainManager>,
    cover: &Arc<LandCoverManager>,
    population: &Arc<PopulationManager>,
    control: &ExportControl,
) -> Result<Report, String> {
    prepare_with_progress(request, terrain, cover, population, control, |_| {})
}

pub(crate) fn prepare_with_progress(
    request: &Requirements,
    terrain: &Arc<TerrainManager>,
    cover: &Arc<LandCoverManager>,
    population: &Arc<PopulationManager>,
    control: &ExportControl,
    mut phase: impl FnMut(&'static str),
) -> Result<Report, String> {
    use crate::engine::download_tracker::DownloadControlState;
    if terrain.config().downloads_offline {
        return Err("Turn off Work Offline to prepare missing data.".into());
    }
    match terrain.download_control_state() {
        DownloadControlState::Offline => {
            return Err("Turn off Work Offline to prepare missing data.".into());
        }
        DownloadControlState::Paused => {
            return Err("Resume downloads to prepare missing data.".into());
        }
        DownloadControlState::Running => {}
    }
    phase("Planning the source checks…");
    let (bounds, probes, capped) = request.plan(control)?;
    if capped {
        return Err(
            "Task is capped; narrow its bounds or increase sampling resolution before preparation."
                .into(),
        );
    }
    let (tiles, tile_cap) = terrain.count_area_missing_tiles(bounds);
    if tile_cap || tiles > MAX_PREPARE_TILES {
        return Err(format!(
            "Task requires more than the bounded {MAX_PREPARE_TILES} terrain tile preparation limit."
        ));
    }
    phase("Preparing missing source data…");
    crate::engine::download_tracker::with_task_cancellation(control.flag.clone(), || {
        crate::engine::download_tracker::with_download_trigger(
            crate::engine::download_tracker::DownloadTrigger::UserRequestedArea,
            || {
                for p in &probes {
                    control.check()?;
                    terrain.get_elevation_sample_blocking(p.lat, p.lon);
                    if request.land_cover || request.ambient_noise {
                        cover.fetch_tile_for_point(p.lat, p.lon);
                    }
                }
                if request.population || request.ambient_noise {
                    let countries = crate::engine::population::country_codes_for_bounds(&bounds);
                    if countries.len() > 16 {
                        return Err(
                            "Population preparation is capped at 16 selected countries.".into()
                        );
                    }
                    for country in countries {
                        control.check()?;
                        population.fetch_tile_for_country(country);
                    }
                }
                if request.measured_surfaces {
                    if let Geometry::Links { pairs, .. } = &request.geometry {
                        for (i, pair) in pairs.iter().enumerate() {
                            control.check()?;
                            let a = crate::engine::itm_dsm::Site {
                                id: (i * 2 + 1) as u32,
                                name: "Offline task A".into(),
                                lat: pair[0].lat,
                                lon: pair[0].lon,
                            };
                            let b = crate::engine::itm_dsm::Site {
                                id: (i * 2 + 2) as u32,
                                name: "Offline task B".into(),
                                lat: pair[1].lat,
                                lon: pair[1].lon,
                            };
                            crate::engine::itm_dsm::prepare_link(&a, &b);
                        }
                    } else {
                        let centers = match &request.geometry {
                            Geometry::Coverage { centers, .. } => centers.as_slice(),
                            Geometry::SiteFinder { .. } => probes.as_slice(),
                            Geometry::Links { .. } => &[],
                        };
                        for (i, p) in centers.iter().take(16).enumerate() {
                            control.check()?;
                            crate::engine::itm_dsm::prepare_node_blob(&surface_site(*p, i), cover);
                        }
                    }
                }
                control.check()?;
                phase("Rechecking source data on disk…");
                check(request, terrain, cover, population, control)
            },
        )
    })
}

/// A throwaway ITM surface-cache site at `point`; ids only need to be distinct within one task.
fn surface_site(point: Point, index: usize) -> crate::engine::itm_dsm::Site {
    crate::engine::itm_dsm::Site {
        id: index as u32 + 1,
        name: "Offline task surface".into(),
        lat: point.lat,
        lon: point.lon,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialize against the other tests that use the process-wide surface
    /// store, and put that store back afterwards.
    ///
    /// [`check`] calls `local_raster::restore_surfaces`, which retains only the
    /// rasters in its own source list and drops every other one. Without this,
    /// a concurrent native-surface test — the `map::dsm::opacity_tests` pair,
    /// for instance — loses its rasters partway through and fails on a `None`
    /// lookup. The guard is the same one `TestSurfaceStoreRestore` documents as
    /// its precondition.
    /// Tuple fields drop left to right, so the store is put back first and the
    /// lock is released only after that, which is the order the restore
    /// documents.
    fn surface_store_guard() -> (
        crate::engine::local_raster::TestSurfaceStoreRestore,
        std::sync::MutexGuard<'static, ()>,
    ) {
        let guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let restore = crate::engine::local_raster::TestSurfaceStoreRestore::isolate();
        (restore, guard)
    }

    #[test]
    fn enabled_sources_decode_valid_disk_and_reject_corrupt_or_missing_without_network() {
        let _guard = surface_store_guard();
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        for (case, values) in [
            ("missing", None),
            ("corrupt", None),
            ("valid", Some([100.0_f32; 4])),
            ("nodata", Some([f32::NAN; 4])),
        ] {
            let d = tempfile::tempdir().unwrap();
            let tile = d
                .path()
                .join("terrain/3dep/3dep_v2_-122.50000_47.50000_-122.00000_48.00000.tif");
            std::fs::create_dir_all(tile.parent().unwrap()).unwrap();
            if let Some(values) = values {
                TiffEncoder::new(std::fs::File::create(&tile).unwrap())
                    .unwrap()
                    .new_image::<Gray32Float>(2, 2)
                    .unwrap()
                    .write_data(&values)
                    .unwrap();
            } else if case == "corrupt" {
                std::fs::write(&tile, b"not a raster").unwrap();
            }
            let terrain = TerrainManager::with_config_prepared(
                Some(d.path().join("terrain")),
                crate::engine::terrain::TerrainManagerConfig {
                    enable_3dep: true,
                    enable_3dep_s3_mirror: false,
                    enable_glo30: false,
                    enable_legacy_skadi_fallback: false,
                    downloads_offline: false,
                    three_dep_target_resolution_m: 30.,
                    ..Default::default()
                },
            );
            let cover = LandCoverManager::new(Some(d.path().join("cover")));
            let population = PopulationManager::new(Some(d.path().join("population")));
            let request = Requirements {
                geometry: Geometry::Links {
                    pairs: vec![[
                        Point {
                            lat: 47.5,
                            lon: -122.5,
                        },
                        Point {
                            lat: 47.5,
                            lon: -122.4999,
                        },
                    ]],
                    spacing_m: 100.,
                },
                land_cover: false,
                basemap_zooms: Some([8, 12]),
                ..Default::default()
            };
            let report = check(
                &request,
                &terrain,
                &cover,
                &population,
                &ExportControl::default(),
            )
            .unwrap();
            assert_eq!(
                report.rows[0].status,
                if case == "valid" {
                    Status::Ready
                } else {
                    Status::Missing
                },
                "{case}"
            );
            assert_eq!(report.ready, case == "valid", "{case}");
            assert!(
                report
                    .rows
                    .iter()
                    .any(|row| row.dataset == "basemap" && row.optional)
            );
            assert_eq!(
                cover
                    .download_attempts
                    .load(std::sync::atomic::Ordering::Relaxed),
                0
            );
            assert!(
                terrain
                    .tile_statuses()
                    .iter()
                    .all(|tile| tile.kind != crate::engine::terrain::TileStatusKind::Downloading)
            );
        }
    }
    #[test]
    fn disk_only_missing_disabled_sources_and_cancel_have_zero_landcover_requests() {
        let _guard = surface_store_guard();
        let d = tempfile::tempdir().unwrap();
        let terrain = TerrainManager::with_config_prepared(
            Some(d.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        );
        let cover = LandCoverManager::new(Some(d.path().join("cover")));
        let population = PopulationManager::new(Some(d.path().join("population")));
        let request = Requirements {
            geometry: Geometry::Links {
                pairs: vec![[
                    Point { lat: 10., lon: 10. },
                    Point {
                        lat: 10.,
                        lon: 10.001,
                    },
                ]],
                spacing_m: 100.,
            },
            land_cover: true,
            ..Default::default()
        };
        let c = ExportControl::default();
        let report = check(&request, &terrain, &cover, &population, &c).unwrap();
        assert!(!report.ready);
        assert_eq!(report.rows[0].status, Status::Unsupported);
        assert_eq!(report.rows[1].status, Status::Missing);
        assert!(!report.calculation_cache_reuse);
        assert_eq!(
            cover
                .download_attempts
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        c.cancel();
        assert!(check(&request, &terrain, &cover, &population, &c).is_err());
    }
    #[test]
    fn coverage_plan_uses_each_frozen_radius_and_rejects_partial_overrides() {
        let centers = vec![Point { lat: 0., lon: 0. }, Point { lat: 0., lon: 1. }];
        let mut request = Requirements {
            geometry: Geometry::Coverage {
                centers: centers.clone(),
                range_m: 1000.,
                source_ranges_m: vec![100., 2000.],
                resolution_m: 1000.,
            },
            ..Default::default()
        };
        let (bounds, _, capped) = request.plan(&ExportControl::default()).unwrap();
        assert!(!capped);
        assert!(bounds.west > -0.001);
        assert!(bounds.east > 1.015);
        request.geometry = Geometry::Coverage {
            centers,
            range_m: 1000.,
            source_ranges_m: vec![100.],
            resolution_m: 1000.,
        };
        assert!(request.plan(&ExportControl::default()).is_err());
    }

    #[test]
    fn task_caps_and_refinement_are_explicit() {
        let c = ExportControl::default();
        let mut r = Requirements {
            max_probes: 2,
            ..Default::default()
        };
        assert!(r.plan(&c).unwrap().2);
        r.geometry = Geometry::Links {
            pairs: vec![[
                Point { lat: 1., lon: 1. },
                Point {
                    lat: 1.,
                    lon: 1.001,
                },
            ]],
            spacing_m: 100.,
        };
        r.max_probes = 100;
        assert!(!r.plan(&c).unwrap().2);
        c.cancel();
        assert!(r.plan(&c).is_err());
    }
    #[test]
    fn capped_paths_validate_both_endpoints_before_sampling() {
        let request = Requirements {
            geometry: Geometry::Links {
                pairs: vec![[Point { lat: 1., lon: 1. }, Point { lat: 100., lon: 1. }]],
                spacing_m: 1.,
            },
            max_probes: 1,
            ..Default::default()
        };
        assert!(
            request
                .plan(&ExportControl::default())
                .unwrap_err()
                .contains("WGS84")
        );
    }
    #[test]
    fn missing_and_partial_are_distinct_from_ready() {
        assert_eq!(row("d", 0, 3, false, "").status, Status::Missing);
        assert_eq!(row("d", 2, 3, false, "").status, Status::Partial);
        assert_eq!(row("d", 3, 3, false, "").status, Status::Ready);
        assert_eq!(row("d", 3, 3, true, "").status, Status::Capped);
    }
}
