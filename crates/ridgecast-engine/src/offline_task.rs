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
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub lat: f64,
    pub lon: f64,
}
/// The ground a task will sample; `plan` turns it into probe points. Distances are metres.
/// `resolution_m` is the grid spacing, and Site Finder `refinement` halves it that many times.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
        /// Direct path targets. An empty list checks the area coverage objective.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        targets: Vec<Point>,
        /// Candidate placement for direct paths. Defaults to the highest ground sample.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_sampling: Option<crate::engine::site_finder::SiteSampleMode>,
    },
}
pub const MAX_PLAN_PROBES: usize = 50_000;
pub const MAX_PREPARE_TILES: usize = 512;
pub const MAX_POPULATION_COUNTRIES: usize = 16;
pub const ESTIMATED_TERRAIN_TILE_BYTES: u64 = 32 * 1024 * 1024;
pub const ESTIMATED_LANDCOVER_TILE_BYTES: u64 = 16 * 1024 * 1024;

fn uses_modeled_clutter(geometry: &Geometry) -> bool {
    let settings = crate::engine::propagation::settings();
    settings.model == crate::engine::propagation::PropagationModel::ItmLongleyRice
        && settings.itm_dsm.coarse_global_obstruction
        && matches!(geometry, Geometry::Links { .. } | Geometry::Coverage { .. })
}

/// What an offline task needs on disk: its geometry plus which optional datasets it uses.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    /// Frozen display source for the optional background tile check.
    pub basemap_source: crate::basemap::BaseMap,
    /// Inclusive minimum and maximum basemap zooms.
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
                targets: Vec::new(),
                target_sampling: None,
            },
            land_cover: true,
            population: false,
            ambient_noise: false,
            measured_surfaces: false,
            site_water_classification: false,
            basemap_source: Default::default(),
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
    /// First provider or cache-write error encountered during explicit preparation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preparation_issue: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}
/// Disk-only readiness for a task. `requirements_sha256` hashes the serialized requirements so
/// a later `prepare` can be matched to the report it came from.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Report {
    /// Session-only observations. A historical report cannot attest current availability.
    #[serde(skip)]
    pub observations: crate::engine::source_health::Observations,
    /// Versioned cold-read evidence. Historical reports have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<crate::offline_verification::Evidence>,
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
        self.plan_scoped(control, &mut Vec::new())
    }

    fn plan_scoped(
        &self,
        control: &ExportControl,
        owners: &mut Vec<usize>,
    ) -> Result<(RasterBounds, Vec<Point>, bool), String> {
        if let Some([min, max]) = self.basemap_zooms
            && (min > max || max > 23)
        {
            return Err("Basemap zooms must be ordered within 0..23.".into());
        }
        if self.site_water_classification && !matches!(self.geometry, Geometry::SiteFinder { .. }) {
            return Err("Site Finder water exclusion requires a Site Finder task.".into());
        }
        if !(1..=MAX_PLAN_PROBES).contains(&self.max_probes) {
            return Err(format!("max_probes must be 1..={MAX_PLAN_PROBES}"));
        }
        let mut probes = Vec::new();
        let capped = std::cell::Cell::new(false);
        let mut add = |p: Point, owner: usize| -> Result<(), String> {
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
                owners.push(owner);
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
                for (index, pair) in pairs.iter().enumerate() {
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
                        add(
                            Point {
                                lat: pair[0].lat + (pair[1].lat - pair[0].lat) * t,
                                lon: pair[0].lon + (pair[1].lon - pair[0].lon) * t,
                            },
                            index,
                        )?;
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
                targets,
                target_sampling,
            } => {
                if !range_m.is_finite()
                    || *range_m < 0.
                    || !resolution_m.is_finite()
                    || *resolution_m < 1.
                    || *refinement > 8
                {
                    return Err("Invalid Site Finder range/resolution/refinement.".into());
                }
                let scan = crate::headless::Bounds {
                    min_lat: bounds.south,
                    min_lon: bounds.west,
                    max_lat: bounds.north,
                    max_lon: bounds.east,
                };
                scan.validate()?;
                if targets.is_empty() {
                    areas.push(crate::site_finder_population::evaluation_bounds(
                        scan.as_engine_tuple(),
                        None,
                        *range_m,
                    ));
                } else {
                    if targets.len() > crate::engine::site_finder::MAX_TARGET_POINTS
                        || targets.iter().any(|target| !valid_point(target))
                    {
                        return Err("Use up to 64 Site Finder targets inside WGS84 bounds.".into());
                    }
                    areas.push(*bounds);
                    plan_target_paths(
                        scan,
                        targets,
                        *resolution_m,
                        *refinement,
                        target_sampling
                            .unwrap_or(crate::engine::site_finder::SiteSampleMode::HexHighest),
                        self.max_probes,
                        &capped,
                        &mut add,
                    )?;
                }
            }
        }
        let spacing = match &self.geometry {
            Geometry::Links { .. } => None,
            Geometry::Coverage { resolution_m, .. } => Some(*resolution_m),
            Geometry::SiteFinder {
                resolution_m,
                refinement,
                targets,
                ..
            } => targets
                .is_empty()
                .then(|| *resolution_m / 2f64.powi(*refinement as i32)),
        };
        if let Some(spacing) = spacing {
            for (index, b) in areas.iter().enumerate() {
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
                    add(
                        Point {
                            lat: b.south + (b.north - b.south) * y as f64 / ny as f64,
                            lon: b.west + (b.east - b.west) * x as f64 / nx as f64,
                        },
                        index,
                    )?;
                }
            }
        }
        let first = *areas.first().ok_or("No task bounds")?;
        let mut bounds = areas.iter().fold(first, |a, b| RasterBounds {
            west: a.west.min(b.west),
            east: a.east.max(b.east),
            south: a.south.min(b.south),
            north: a.north.max(b.north),
        });
        if self.has_target_paths() {
            for point in &probes {
                extend_bounds(&mut bounds, *point);
            }
        }
        Ok((bounds, probes, capped.get()))
    }

    fn has_target_paths(&self) -> bool {
        matches!(&self.geometry, Geometry::SiteFinder { targets, .. } if !targets.is_empty())
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Stream paths into the caller budget without building a second target list"
)]
fn plan_target_paths(
    scan: crate::headless::Bounds,
    targets: &[Point],
    mut resolution_m: f64,
    refinement: u8,
    sampling: crate::engine::site_finder::SiteSampleMode,
    max_probes: usize,
    capped: &std::cell::Cell<bool>,
    add: &mut impl FnMut(Point, usize) -> Result<(), String>,
) -> Result<(), String> {
    use crate::engine::site_finder::{self, SiteSampleMode};
    use crate::engine::terrain::{haversine_distance_m, profile_point};
    let mut seen = std::collections::HashSet::new();
    let mut add = |lat: f64, lon: f64| {
        if seen.insert((lat.to_bits(), lon.to_bits())) {
            add(Point { lat, lon }, 0)?;
        }
        Ok::<_, String>(())
    };
    for target in targets {
        add(target.lat, target.lon)?;
    }
    let cells = site_finder::count_scan_points(scan.as_engine_tuple(), resolution_m);
    if cells == 0 {
        return Err("No Site Finder cells fit those bounds at this resolution.".into());
    }
    if cells > max_probes as u64 || capped.get() {
        capped.set(true);
        return Ok(());
    }
    let mid_lat = (scan.min_lat + scan.max_lat) * 0.5;
    let mut points = site_finder::scan_points_for_bounds(scan.as_engine_tuple(), resolution_m);
    for depth in 0..=refinement {
        for &center in &points {
            add(center.0, center.1)?;
            let mut origins = vec![center];
            if sampling != SiteSampleMode::HexCenter {
                for origin in site_finder::site_origin_probe_points(center, resolution_m, mid_lat) {
                    add(origin.0, origin.1)?;
                    if matches!(
                        sampling,
                        SiteSampleMode::HexHighest | SiteSampleMode::HexHighestLandCover
                    ) {
                        origins.push(origin);
                    }
                }
            }
            for origin in origins {
                for target in targets {
                    let distance = haversine_distance_m(origin.0, origin.1, target.lat, target.lon);
                    let intervals = site_finder::target_profile_sample_count(distance) - 1;
                    for index in 0..intervals {
                        let (lat, lon) = profile_point(
                            origin,
                            (target.lat, target.lon),
                            index as f64 / intervals as f64,
                        );
                        add(lat, lon)?;
                        if capped.get() {
                            return Ok(());
                        }
                    }
                }
            }
        }
        if depth == refinement {
            break;
        }
        let child_res = resolution_m * site_finder::SUBDIVISION_RESOLUTION_RATIO;
        let mut children = std::collections::HashSet::new();
        let mut next = Vec::new();
        for (lat, lon) in points {
            for point in site_finder::subdivide_hex(lat, lon, resolution_m) {
                if children.insert(site_finder::latlon_to_hex_global(
                    point.0, point.1, child_res,
                )) {
                    if next.len() == max_probes {
                        capped.set(true);
                        return Ok(());
                    }
                    next.push(point);
                }
            }
        }
        points = next;
        resolution_m = child_res;
    }
    Ok(())
}

fn extend_bounds(bounds: &mut RasterBounds, p: Point) {
    bounds.west = bounds.west.min(p.lon);
    bounds.east = bounds.east.max(p.lon);
    bounds.south = bounds.south.min(p.lat);
    bounds.north = bounds.north.max(p.lat);
}

fn target_probe_regions(probes: &[Point]) -> Vec<RasterBounds> {
    // A date-line crossing is two local groups here, never a near-global rectangle.
    let mut groups = std::collections::BTreeMap::new();
    for &p in probes {
        let group = (p.lat.floor() as i32, p.lon.floor() as i32);
        extend_bounds(
            groups.entry(group).or_insert(RasterBounds {
                west: p.lon,
                east: p.lon,
                south: p.lat,
                north: p.lat,
            }),
            p,
        );
    }
    groups.into_values().collect()
}

fn source_regions(
    request: &Requirements,
    bounds: RasterBounds,
    probes: &[Point],
) -> Vec<RasterBounds> {
    if request.has_target_paths() {
        target_probe_regions(probes)
    } else {
        vec![bounds]
    }
}

fn task_country_codes(regions: &[RasterBounds]) -> std::collections::BTreeSet<&'static str> {
    regions
        .iter()
        .flat_map(crate::engine::population::country_codes_for_bounds)
        .collect()
}

fn count_region_tiles(
    regions: &[RasterBounds],
    control: &ExportControl,
    count: impl Fn(RasterBounds) -> (usize, bool),
) -> Result<(usize, bool), String> {
    let mut total = 0usize;
    let mut capped = false;
    for &region in regions {
        control.check()?;
        let (tiles, truncated) = count(region);
        total = total.saturating_add(tiles);
        capped |= truncated;
    }
    Ok((total, capped))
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
        preparation_issue: None,
        optional: false,
    }
}
pub(crate) fn tile_row(
    name: &str,
    valid: usize,
    total: usize,
    status: Option<Status>,
    note: String,
) -> DataReadiness {
    let mut result = row(name, valid, total, false, &note);
    result.optional = true;
    if let Some(status) = status {
        result.status = status;
    } else {
        result.missing_files = Some(total - valid);
    }
    result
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
    use crate::offline_verification::{OfflineAreaManifest, verify_offline};
    verify_offline(
        &OfflineAreaManifest::new(request, terrain, cover, population),
        control,
    )
}
pub(crate) fn check_inner(
    request: &Requirements,
    terrain: &TerrainManager,
    cover: &LandCoverManager,
    sources: &[crate::engine::local_raster::LocalRasterSource],
    population: &PopulationManager,
    control: &ExportControl,
    files: &mut crate::offline_verification::Files,
) -> Result<Report, String> {
    let mut owners = Vec::new();
    let (bounds, probes, capped) = request.plan_scoped(control, &mut owners)?;
    let regions = source_regions(request, bounds, &probes);
    let blob_footprints =
        request.measured_surfaces && matches!(request.geometry, Geometry::Coverage { .. });
    let mut unavailable = Vec::new();
    if request.land_cover || request.ambient_noise || blob_footprints {
        let mut crops = sources.to_vec();
        for source in &mut crops {
            control.check()?;
            source.enabled &= probes.iter().any(|p| source.bounds.contains(p.lat, p.lon));
        }
        cover.apply_worldcover(LandCoverManager::prepare_crops(
            &crops,
            control,
            Some(&mut unavailable),
        )?)?;
    }
    let crop_issue = (!unavailable.is_empty()).then(|| format!(
        "Registered land-cover crops {unavailable:?} are missing or unreadable. Restore or re-import those crops. Counts include usable fallback sources."
    ));
    terrain.restore_local_sources(control);
    let settings = crate::engine::propagation::settings();
    let site_finder = matches!(request.geometry, Geometry::SiteFinder { .. });
    let checks_measured_surfaces = request.measured_surfaces && !site_finder;
    if checks_measured_surfaces {
        crate::engine::local_raster::restore_surfaces(&settings.itm_dsm.local_surfaces, control);
    }
    // Probes are grouped by pair or center. Keep only the current overlay pinned.
    let mut previous_owner = None;
    let mut surface_overlay = None;
    let countries = if request.population || request.ambient_noise {
        task_country_codes(&regions)
    } else {
        Default::default()
    };
    let terrain_config = terrain.config();
    let mut observations = crate::engine::source_health::Observations::default();
    if request.population || request.ambient_noise {
        observations.catalog(&countries, population);
    }
    for country in countries.iter().take(MAX_POPULATION_COUNTRIES) {
        control.check()?;
        if population.load_cached_country(country) {
            // Verify the downloaded file even if no probe uses a pixel.
            files.record("population", population.country_path(country));
        }
    }
    let population_tiles = population.loaded_tiles();
    let crops = cover.worldcover_sources();
    let mut dem = 0;
    let mut land = 0;
    let mut pop = 0;
    let mut surface = 0;
    let modeled = uses_modeled_clutter(&request.geometry);
    let mut modeled_ready = 0;
    let mut modeled_missing = std::collections::HashSet::new();
    for (index, p) in probes.iter().enumerate() {
        control.check()?;
        let mut fallback = false;
        let sample = terrain
            .cached_worker_sampler()
            .sample_traced(p.lat, p.lon, |source| {
                fallback |= match source {
                    ElevationSource::LocalDem => terrain_config
                        .local_dem_sources
                        .iter()
                        .any(|s| s.enabled && s.bounds.contains(p.lat, p.lon)),
                    _ => true,
                };
            });
        if let Some(path) = terrain.offline_source_file(sample.source, p.lat, p.lon) {
            observations.terrain(sample.source, &terrain_config, fallback);
            files.record("terrain", path);
            dem += 1;
        }
        if modeled {
            if sample.source == ElevationSource::Gedtm30 {
                if terrain
                    .coarse_obstruction_height(p.lat, p.lon, sample, false)
                    .is_some()
                {
                    if let Some(path) =
                        terrain.offline_source_file(ElevationSource::Glo30, p.lat, p.lon)
                    {
                        files.record("modeled_global_obstruction", path);
                    }
                    modeled_ready += 1;
                } else {
                    modeled_missing.insert((p.lon.floor() as i32, p.lat.floor() as i32));
                }
            } else if sample.source != ElevationSource::Fallback {
                modeled_ready += 1;
            }
        }
        if (request.land_cover || request.ambient_noise)
            && let Some(tile) = cover.load_cached_tile_for_point_arc(p.lat, p.lon)
            && let Some(category) = cover
                .categorical_sample(p.lat, p.lon)
                .filter(|v| v.mapped_class.is_some())
        {
            observations.cover(
                category.provider,
                LandCoverManager::nlcd_applies(p.lat, p.lon),
            );
            let path = crops
                .iter()
                .find(|s| s.enabled && tile.id.ends_with(&s.sha256))
                .map_or_else(
                    || cover.cache_dir().join(format!("{}.tif", tile.id)),
                    |s| s.cached_path.clone(),
                );
            files.record("categorical_land_cover", path);
            land += 1;
        }
        if (request.population || request.ambient_noise)
            && let Some((tile, density)) = population_tiles.iter().find_map(|tile| {
                let density = tile.population_density_at_point(p.lat, p.lon)?;
                (!request.ambient_noise
                    || tile
                        .population_density_in_circle(p.lat, p.lon, 25.)
                        .is_some())
                .then_some((tile, density))
            })
        {
            observations.population(&tile.iso3, density);
            pop += 1;
        }
        if checks_measured_surfaces {
            let owner = owners[index];
            if previous_owner != Some(owner) {
                surface_overlay = match &request.geometry {
                    Geometry::Links { pairs, .. } => {
                        let pair = pairs[owner];
                        crate::engine::itm_dsm::restore_cached_link(
                            &surface_site(pair[0], owner * 2),
                            &surface_site(pair[1], owner * 2 + 1),
                        )
                    }
                    Geometry::Coverage { centers, .. } if owner < 16 => {
                        crate::engine::itm_dsm::restore_cached_node_blob(
                            &surface_site(centers[owner], owner),
                            cover,
                        )
                    }
                    _ => None,
                };
                previous_owner = Some(owner);
            }
            if surface_overlay.as_ref().is_some_and(|overlay| {
                matches!(
                    overlay.sample_obstruction_height_with_policy(
                        p.lat,
                        p.lon,
                        settings.itm_dsm.ground_policy
                    ),
                    crate::engine::itm_dsm::SurfaceSample::Measured(_)
                )
            }) {
                surface += 1;
            }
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
    if !terrain_config.enable_3dep
        && !terrain_config.enable_3dep_s3_mirror
        && !terrain_config.enable_gedtm30
        && !terrain_config.enable_glo30
        && !terrain_config.enable_legacy_skadi_fallback
        && !terrain_config.local_dem_sources.iter().any(|s| s.enabled)
    {
        rows[0].status = Status::Unsupported;
        rows[0].note="All terrain sources are disabled; constant fallback elevation cannot establish task readiness.".into();
    }
    let (missing, tile_cap) = count_region_tiles(&regions, control, |bounds| {
        terrain.count_area_missing_tiles(bounds)
    })?;
    rows[0].missing_files = Some(missing);
    rows[0].estimated_prepare_bytes = Some(missing as u64 * ESTIMATED_TERRAIN_TILE_BYTES);
    if tile_cap && dem < probes.len() {
        rows[0].status = Status::Capped;
    }
    if modeled {
        let mut r = row(
            "modeled_global_obstruction",
            modeled_ready,
            probes.len(),
            capped,
            "Checks the cached GLO-30 surface where GEDTM30 supplies ground; other valid terrain needs no paired estimate. NoData remains unavailable.",
        );
        // A missing or invalid sample may come from NoData inside an existing
        // tile, so this is an upper-bound estimate rather than a file count.
        r.estimated_prepare_bytes =
            Some(modeled_missing.len() as u64 * ESTIMATED_TERRAIN_TILE_BYTES);
        if !terrain_config.enable_gedtm30 || !terrain_config.enable_glo30 {
            r.status = Status::Unsupported;
            r.note = "Enable both GEDTM30 and GLO-30 to prepare the modeled obstruction estimate."
                .into();
        }
        rows.push(r);
    }
    if request.land_cover || request.ambient_noise {
        let mut r = row(
            "categorical_land_cover",
            land,
            probes.len(),
            capped,
            "NLCD has priority, followed by registered crops and applicable automatic fallback sources. This check uses local data.",
        );
        let (n, cap) = count_region_tiles(&regions, control, |bounds| {
            cover.count_area_missing_tiles(bounds)
        })?;
        r.missing_files = Some(n);
        r.estimated_prepare_bytes = Some(n as u64 * ESTIMATED_LANDCOVER_TILE_BYTES);
        r.preparation_issue = crop_issue.clone();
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
    if request.measured_surfaces && site_finder {
        rows.push(tile_row(
            "measured_surfaces", 0, 0, Some(Status::Unsupported),
            "Site Finder uses categorical clutter when enabled. Measured LiDAR surfaces apply to links and coverage.".into(),
        ));
    } else if checks_measured_surfaces {
        let needs_capped_public = surface < probes.len()
            && match &request.geometry {
                Geometry::Links { .. } => false,
                Geometry::Coverage { centers, .. } => centers.len() > 16,
                Geometry::SiteFinder { .. } => false,
            };
        let mut r = row(
            "measured_surfaces",
            surface,
            probes.len(),
            capped || needs_capped_public,
            "Counts heights accepted by the current ground policy in the selected corridor or clutter blob. Public scan/blob preparation is bounded to 16 sites; narrow capped tasks. Missing survey pixels keep categorical fallback.",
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
        if blob_footprints {
            r.preparation_issue = crop_issue;
        }
        rows.push(r);
    }
    rows.extend(task_tile_rows(
        request, bounds, terrain, population, control, false,
    )?);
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
        observations,
        verification: None,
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
/// Uses the managers' effective cache layout. Custom roots hold Walkers providers directly,
/// while the default layout places them under map_tiles beside terrain and population.
fn task_tile_rows(
    request: &Requirements,
    bounds: RasterBounds,
    terrain: &TerrainManager,
    population: &PopulationManager,
    control: &ExportControl,
    prepare: bool,
) -> Result<Vec<DataReadiness>, String> {
    if request.basemap_zooms.is_none() && !request.site_water_classification {
        return Ok(Vec::new());
    }
    let root = population
        .cache_dir()
        .parent()
        .ok_or("Missing task cache root")?;
    let mut rows = Vec::new();
    if request.site_water_classification
        && let Geometry::SiteFinder {
            bounds: scan,
            resolution_m,
            ..
        } = request.geometry
    {
        let footprint = crate::engine::site_finder::water_footprint_bounds(scan, resolution_m);
        rows.push(crate::water_vector::task::inspect(
            &root.join("water_vector"),
            footprint,
            prepare,
            control,
        )?);
    }
    if let Some(zooms) = request.basemap_zooms {
        let map_bounds = match request.geometry {
            Geometry::SiteFinder {
                bounds: scan,
                ref targets,
                ..
            } if !targets.is_empty() => scan,
            _ => bounds,
        };
        let map_tiles = if terrain.cache_dir() == root {
            root.to_owned()
        } else {
            root.join("map_tiles")
        };
        rows.push(crate::basemap::cache::inspect(
            &map_tiles,
            request.basemap_source,
            zooms,
            map_bounds,
            prepare,
            control,
        )?);
    }
    Ok(rows)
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

pub fn prepare_with_progress(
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
    let generation = crate::engine::download_tracker::current_download_generation();
    phase("Planning the source checks…");
    let (bounds, probes, capped) = request.plan(control)?;
    if capped {
        return Err(
            "Task is capped; narrow its bounds or increase sampling resolution before preparation."
                .into(),
        );
    }
    let regions = source_regions(request, bounds, &probes);
    let (tiles, tile_cap) = count_region_tiles(&regions, control, |bounds| {
        terrain.count_area_missing_tiles(bounds)
    })?;
    let modeled = uses_modeled_clutter(&request.geometry);
    let auxiliary_tiles = if modeled {
        probes
            .iter()
            .map(|p| (p.lon.floor() as i32, p.lat.floor() as i32))
            .collect::<std::collections::HashSet<_>>()
            .len()
    } else {
        0
    };
    if tile_cap || tiles.saturating_add(auxiliary_tiles) > MAX_PREPARE_TILES {
        return Err(format!(
            "Task requires more than the bounded {MAX_PREPARE_TILES} terrain tile preparation limit."
        ));
    }
    phase("Preparing missing source data…");
    crate::engine::download_tracker::with_download_generation(generation, || {
        crate::engine::download_tracker::with_task_cancellation(control.flag.clone(), || {
            crate::engine::download_tracker::with_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::UserRequestedArea,
                || {
                    // A resident tile may have been evicted since it was used.
                    // Reuse the providers' shared transfer claims and only
                    // tiles whose backing files are still current.
                    let prepare_terrain = terrain.fork_for_link_cache();
                    let prepare_cover = cover
                        .fork_for_link_cache()
                        .ok_or("Land-cover sources changed. Retry preparation.")?;
                    let mut prepared_surface_tiles = std::collections::HashSet::new();
                    for p in &probes {
                        control.check()?;
                        let sample = prepare_terrain.get_elevation_sample_blocking(p.lat, p.lon);
                        if modeled
                            && sample.source == ElevationSource::Gedtm30
                            && prepared_surface_tiles
                                .insert((p.lon.floor() as i32, p.lat.floor() as i32))
                        {
                            prepare_terrain.prepare_coarse_obstruction_profile(
                                &[sample],
                                (p.lat, p.lon),
                                (p.lat, p.lon),
                                &|| control.check().is_ok(),
                            );
                        }
                        if request.land_cover || request.ambient_noise {
                            prepare_cover.fetch_tile_for_point(p.lat, p.lon);
                        }
                    }
                    if request.population || request.ambient_noise {
                        let countries = task_country_codes(&regions);
                        if countries.len() > 16 {
                            return Err(
                                "Population preparation is capped at 16 selected countries.".into(),
                            );
                        }
                        for country in countries {
                            control.check()?;
                            population.prepare_country(country);
                        }
                    }
                    if request.measured_surfaces
                        && !matches!(request.geometry, Geometry::SiteFinder { .. })
                    {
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
                                _ => &[],
                            };
                            for (i, p) in centers.iter().take(16).enumerate() {
                                control.check()?;
                                crate::engine::itm_dsm::prepare_node_blob(
                                    &surface_site(*p, i),
                                    cover,
                                );
                            }
                        }
                    }
                    control.check()?;
                    drop((prepare_terrain, prepare_cover));
                    phase("Preparing selected map tiles...");
                    let prepared =
                        task_tile_rows(request, bounds, terrain, population, control, true)?;
                    phase("Rechecking source data on disk…");
                    let mut report = check(request, terrain, cover, population, control)?;
                    for row in prepared {
                        if let Some(issue) = row.preparation_issue
                            && let Some(final_row) = report
                                .rows
                                .iter_mut()
                                .find(|r| r.dataset == row.dataset && r.status != Status::Ready)
                        {
                            final_row.preparation_issue = Some(issue);
                        }
                    }
                    Ok(report)
                },
            )
        })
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

    #[test]
    #[ignore = "downloads public GEDTM30 and GLO-30 for offline preparation"]
    fn live_modeled_task_prepares_both_sources_and_restores_offline() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        crate::engine::download_tracker::set_offline(false);
        let root = tempfile::tempdir().unwrap();
        let config = crate::engine::terrain::TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_gedtm30: true,
            enable_glo30: true,
            enable_legacy_skadi_fallback: false,
            ..Default::default()
        };
        let terrain = Arc::new(TerrainManager::with_config(
            Some(root.path().join("terrain")),
            config.clone(),
        ));
        let cover = Arc::new(LandCoverManager::new(Some(root.path().join("cover"))));
        let population = Arc::new(PopulationManager::new(Some(root.path().join("population"))));
        let mut settings = crate::engine::propagation::settings();
        settings.model = crate::engine::propagation::PropagationModel::ItmLongleyRice;
        settings.itm_dsm.coarse_global_obstruction = true;
        let _settings = crate::engine::propagation::enter_settings_snapshot(settings.clone());
        let request = Requirements {
            geometry: Geometry::Links {
                pairs: vec![[
                    Point {
                        lat: 35.75,
                        lon: 139.25,
                    },
                    Point {
                        lat: 35.75,
                        lon: 139.251,
                    },
                ]],
                spacing_m: 100.0,
            },
            land_cover: false,
            ..Default::default()
        };
        let control = ExportControl::default();
        let source = crate::graph::models::NodeProfile {
            id: 1,
            lat: 35.75,
            lon: 139.25,
            ..Default::default()
        }
        .resolve(None);
        let target = crate::graph::models::NodeProfile {
            id: 2,
            lat: 35.75,
            lon: 139.251,
            ..Default::default()
        }
        .resolve(None);
        let mesh = crate::graph::routing::MeshNetwork::new();
        let land_config = crate::engine::landcover::LandCoverConfig {
            enabled: false,
            ..Default::default()
        };
        let glo_path = root
            .path()
            .join("terrain/glo30/Copernicus_DSM_COG_10_N35_00_E139_00_DEM.tif");
        let canceled = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let cancelled_points =
            crate::engine::download_tracker::with_task_cancellation(canceled, || {
                crate::link_path::evaluate_link_along_path(
                    &mesh,
                    &terrain,
                    &cover,
                    &land_config,
                    &source,
                    &target,
                    &settings,
                )
            });
        assert!(cancelled_points.is_empty());
        assert!(!glo_path.exists());
        let points = crate::link_path::evaluate_link_along_path(
            &mesh,
            &terrain,
            &cover,
            &land_config,
            &source,
            &target,
            &settings,
        );
        assert!(!points.is_empty());
        assert!(
            glo_path.exists(),
            "cold path must prepare the auxiliary GLO tile"
        );
        drop(terrain);
        std::fs::remove_file(&glo_path).unwrap();
        let terrain = Arc::new(TerrainManager::with_config(
            Some(root.path().join("terrain")),
            config.clone(),
        ));
        let before = check(&request, &terrain, &cover, &population, &control).unwrap();
        assert_ne!(
            before
                .rows
                .iter()
                .find(|r| r.dataset == "modeled_global_obstruction")
                .unwrap()
                .status,
            Status::Ready
        );
        let after = prepare(&request, &terrain, &cover, &population, &control).unwrap();
        assert_eq!(
            after
                .rows
                .iter()
                .find(|r| r.dataset == "modeled_global_obstruction")
                .unwrap()
                .status,
            Status::Ready
        );
        crate::engine::download_tracker::set_offline(true);
        let restored = TerrainManager::with_config(
            Some(root.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig {
                downloads_offline: true,
                ..config
            },
        );
        let offline = check(&request, &restored, &cover, &population, &control).unwrap();
        assert_eq!(
            offline
                .rows
                .iter()
                .find(|r| r.dataset == "modeled_global_obstruction")
                .unwrap()
                .status,
            Status::Ready
        );
    }

    #[test]
    fn modeled_obstruction_readiness_reports_disabled_sources() {
        let _guard = surface_store_guard();
        let root = tempfile::tempdir().unwrap();
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig {
                enable_gedtm30: false,
                enable_glo30: false,
                downloads_offline: true,
                ..Default::default()
            },
        );
        let cover = LandCoverManager::new(Some(root.path().join("cover")));
        let population = PopulationManager::new(Some(root.path().join("population")));
        let mut settings = crate::engine::propagation::settings();
        settings.model = crate::engine::propagation::PropagationModel::ItmLongleyRice;
        settings.itm_dsm.coarse_global_obstruction = true;
        let _settings = crate::engine::propagation::enter_settings_snapshot(settings);
        let request = Requirements {
            geometry: Geometry::Links {
                pairs: vec![[
                    Point {
                        lat: 35.6,
                        lon: 139.7,
                    },
                    Point {
                        lat: 35.61,
                        lon: 139.7,
                    },
                ]],
                spacing_m: 1_000.0,
            },
            land_cover: false,
            ..Default::default()
        };
        let result = check(
            &request,
            &terrain,
            &cover,
            &population,
            &ExportControl::default(),
        )
        .unwrap();
        let row = result
            .rows
            .iter()
            .find(|row| row.dataset == "modeled_global_obstruction")
            .unwrap();
        assert_eq!(row.status, Status::Unsupported);
        let scan = Requirements {
            geometry: Requirements::default().geometry,
            ..request
        };
        let result = check(
            &scan,
            &terrain,
            &cover,
            &population,
            &ExportControl::default(),
        )
        .unwrap();
        assert!(
            !result
                .rows
                .iter()
                .any(|row| row.dataset == "modeled_global_obstruction")
        );
    }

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
    fn online_task_visits_requested_topographic_tiles_and_obeys_transfer_gate() {
        use crate::engine::download_tracker as tracker;
        let _scope = tracker::TestOfflineScope::new();
        tracker::set_offline(false);
        let dir = tempfile::tempdir().unwrap();
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(dir.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_gedtm30: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: false,
                ..Default::default()
            },
        ));
        let cover = Arc::new(LandCoverManager::new(Some(dir.path().join("cover"))));
        let population = Arc::new(PopulationManager::new(Some(dir.path().join("population"))));
        let request = Requirements {
            geometry: Geometry::Links {
                pairs: vec![[
                    Point { lat: 1., lon: 1. },
                    Point {
                        lat: 1.,
                        lon: 1.001,
                    },
                ]],
                spacing_m: 200.,
            },
            land_cover: false,
            basemap_source: crate::basemap::BaseMap::Topographic,
            basemap_zooms: Some([4, 4]),
            ..Default::default()
        };
        let result = tracker::with_cached_downloads_only(|| {
            prepare(&request, &terrain, &cover, &population, &Default::default())
        });
        assert!(
            result
                .unwrap_err()
                .contains("Basemap preparation interrupted")
        );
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
    fn distant_target_paths_sample_the_short_antimeridian_crossing() {
        use crate::engine::site_finder::{
            SiteSampleMode, hex_to_latlon_global, latlon_to_hex_global,
        };
        let (q, r) = latlon_to_hex_global(0.0, 179.95, 500.0);
        let (lat, lon) = hex_to_latlon_global(q, r, 500.0);
        let mut request = Requirements {
            geometry: Geometry::SiteFinder {
                bounds: RasterBounds {
                    west: lon - 0.0001,
                    east: lon + 0.0001,
                    south: lat - 0.0001,
                    north: lat + 0.0001,
                },
                range_m: 100.0,
                resolution_m: 500.0,
                refinement: 0,
                targets: vec![Point {
                    lat: 0.0,
                    lon: -179.95,
                }],
                target_sampling: Some(SiteSampleMode::HexCenter),
            },
            ..Default::default()
        };
        let control = ExportControl::default();
        let (_, probes, capped) = request.plan(&control).unwrap();
        assert!(!capped);
        assert!(probes.len() > 300);
        assert!(probes.iter().all(|probe| probe.lon.abs() > 179.9));
        assert!(probes.iter().any(|probe| probe.lon == -179.95));
        assert_eq!(target_probe_regions(&probes).len(), 2);

        request.max_probes = 20;
        let (_, probes, capped) = request.plan(&control).unwrap();
        assert!(capped);
        assert_eq!(probes.len(), request.max_probes);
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
