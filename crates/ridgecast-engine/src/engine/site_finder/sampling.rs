use super::{EvaluatedSiteOrigin, SiteOriginReference};
use crate::engine::terrain::{RasterBounds, TerrainManager};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// How the transmit site's position/elevation is sampled within each hex.
// Variant names are serialized in persisted settings, so shortening them would
// break existing configuration files for cosmetic lint compliance.
#[allow(clippy::enum_variant_names)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum SiteSampleMode {
    /// Single elevation sample at the hex center (legacy behavior).
    HexCenter,
    /// Average ground elevation across the hex, antenna at the center.
    HexAverage,
    /// Antenna placed at the highest ground point in the hex.
    HexHighest,
    /// Antenna placed on top of the tallest ground + clutter (tree/building) in the hex.
    HexHighestLandCover,
}

impl SiteSampleMode {
    pub fn needs_land_cover(self, use_clutter: bool) -> bool {
        use_clutter || self == Self::HexHighestLandCover
    }

    pub const ALL: [SiteSampleMode; 4] = [
        SiteSampleMode::HexCenter,
        SiteSampleMode::HexAverage,
        SiteSampleMode::HexHighest,
        SiteSampleMode::HexHighestLandCover,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SiteSampleMode::HexCenter => "Height at Hex Center",
            SiteSampleMode::HexAverage => "Average Height in Hex",
            SiteSampleMode::HexHighest => "Highest Point in Hex",
            SiteSampleMode::HexHighestLandCover => "Highest Point on Land Cover",
        }
    }
}

/// Where a site's rays radiate from, and what the TX stands on.
#[derive(Clone, Copy)]
pub(super) struct SiteOrigin {
    pub(super) lat: f64,
    pub(super) lon: f64,
    /// Overrides the profile's first elevation sample when set.
    /// Includes canopy height when `on_canopy` is true.
    pub(super) elev_override: Option<f64>,
    /// TX antenna stands on top of the clutter rather than under it.
    pub(super) on_canopy: bool,
}

impl SiteOrigin {
    /// The origin recorded with a result. `None` when no measured elevation exists (terrain
    /// fell back to a default) or it is not finite, so a guessed elevation is never published.
    pub(super) fn published(
        &self,
        mode: SiteSampleMode,
        tm: &TerrainManager,
        prepared: Option<&crate::engine::terrain::PreparedTerrain>,
    ) -> Option<EvaluatedSiteOrigin> {
        let elevation_m = if let Some(elevation) = self.elev_override {
            elevation
        } else {
            let mut worker = None;
            let sample =
                sample_elevation_with_prepared(tm, prepared, &mut worker, self.lat, self.lon);
            if sample.source == crate::engine::terrain::ElevationSource::Fallback {
                return None;
            }
            sample.elevation_m
        };
        elevation_m.is_finite().then_some(EvaluatedSiteOrigin {
            lat: self.lat,
            lon: self.lon,
            elevation_m,
            reference: if self.on_canopy {
                SiteOriginReference::CanopyTop
            } else if mode == SiteSampleMode::HexAverage && self.elev_override.is_some() {
                SiteOriginReference::AverageTerrain
            } else {
                SiteOriginReference::Terrain
            },
        })
    }
}

/// Pins terrain blocks covering `candidates` and `extra_points` (plus `padding_m`) into an
/// immutable lock-free rectangular `PreparedTerrain`; returns `None` if the footprint exceeds the
/// pin budget, fails, or is cancelled so callers can fall back to `CachedWorkerTerrainSampler`.
pub(super) fn prepare_terrain_for_candidates(
    tm: &TerrainManager,
    candidates: &[(f64, f64)],
    extra_points: &[(f64, f64)],
    padding_m: f64,
    cancel_flag: &AtomicU64,
    version: u64,
) -> Option<crate::engine::terrain::PreparedTerrain> {
    if candidates.is_empty() || cancel_flag.load(Ordering::Relaxed) != version {
        return None;
    }
    let mut west = f64::INFINITY;
    let mut east = f64::NEG_INFINITY;
    let mut south = f64::INFINITY;
    let mut north = f64::NEG_INFINITY;
    for &(lat, lon) in candidates.iter().chain(extra_points.iter()) {
        if lat.is_finite() && lon.is_finite() {
            west = west.min(lon);
            east = east.max(lon);
            south = south.min(lat);
            north = north.max(lat);
        }
    }
    if !west.is_finite() || !east.is_finite() || !south.is_finite() || !north.is_finite() {
        return None;
    }
    let pad_m = padding_m.max(0.0) + 500.0;
    let lat_pad = pad_m / 111_320.0;
    let outer_lat = (south.abs().max(north.abs()) + lat_pad).min(89.0);
    let lon_pad = pad_m / (111_320.0 * outer_lat.to_radians().cos().abs().max(0.01));
    let bounds = RasterBounds {
        west: (west - lon_pad).clamp(-180.0, 180.0),
        south: (south - lat_pad).clamp(-90.0, 90.0),
        east: (east + lon_pad).clamp(-180.0, 180.0),
        north: (north + lat_pad).clamp(-90.0, 90.0),
    };
    crate::engine::download_tracker::with_download_trigger(
        crate::engine::download_tracker::DownloadTrigger::SiteFinder,
        || {
            tm.prepare_bounds(bounds, &|| cancel_flag.load(Ordering::Relaxed) == version)
                .ok()
        },
    )
}

/// Samples a single elevation from `prepared` when available, lazily falling back to a
/// per-thread `CachedWorkerTerrainSampler` without hitting the global `RwLock<Config>` per point.
pub(super) fn sample_elevation_with_prepared<'a>(
    tm: &'a TerrainManager,
    prepared: Option<&crate::engine::terrain::PreparedTerrain>,
    worker: &mut Option<crate::engine::terrain::CachedWorkerTerrainSampler<'a>>,
    lat: f64,
    lon: f64,
) -> crate::engine::terrain::ElevationSample {
    if let Some(prepared) = prepared
        && let Ok(sample) = prepared.sample(crate::engine::terrain::GeoPoint { lat, lon })
    {
        return crate::engine::terrain::ElevationSample {
            elevation_m: sample.elevation_m.unwrap_or(f64::NAN),
            source: sample.source,
        };
    }
    worker
        .get_or_insert_with(|| tm.cached_worker_sampler())
        .sample(lat, lon)
}

/// Samples a terrain profile from `prepared` (or `CachedWorkerTerrainSampler` fallback).
#[expect(
    clippy::too_many_arguments,
    reason = "Share the scan snapshots and cancellation generation across site and target samples"
)]
pub(super) fn sample_profile_with_prepared(
    tm: &TerrainManager,
    prepared: Option<&crate::engine::terrain::PreparedTerrain>,
    lat1: f64,
    lon1: f64,
    lat2: f64,
    lon2: f64,
    points: usize,
    cancel_flag: &AtomicU64,
    version: u64,
) -> Vec<crate::engine::terrain::ElevationSample> {
    let mut profile = Vec::with_capacity(points);
    let mut worker = None;
    for i in 0..points {
        if i.is_multiple_of(10) && cancel_flag.load(Ordering::Relaxed) != version {
            return Vec::new();
        }
        let t = i as f64 / (points.saturating_sub(1)).max(1) as f64;
        let (lat, lon) = crate::engine::terrain::profile_point((lat1, lon1), (lat2, lon2), t);
        profile.push(sample_elevation_with_prepared(
            tm,
            prepared,
            &mut worker,
            lat,
            lon,
        ));
    }
    profile
}

pub(crate) fn target_profile_sample_count(distance_m: f64) -> usize {
    ((distance_m / 30.0).ceil() as usize).clamp(10, 600)
}

pub(super) fn sample_target_profile_on_demand(
    terrain: &TerrainManager,
    start: (f64, f64),
    end: (f64, f64),
    points: usize,
    active: impl Fn() -> bool,
) -> Vec<crate::engine::terrain::ElevationSample> {
    let mut profile = Vec::with_capacity(points);
    for i in 0..points {
        if !active() {
            return Vec::new();
        }
        let t = i as f64 / (points - 1) as f64;
        let (lat, lon) = crate::engine::terrain::profile_point(start, end, t);
        profile.push(terrain.get_elevation_sample_blocking(lat, lon));
    }
    profile
}

/// Limit one target scan to a bounded number of new one-degree categorical requests.
pub(super) const MAX_TARGET_LAND_COVER_DEGREES: usize = 512;

type LandCoverTileAttempts = std::collections::HashMap<(i32, i32), Arc<std::sync::OnceLock<()>>>;

pub(super) struct TargetLandCoverAcquisition {
    attempted: std::sync::Mutex<LandCoverTileAttempts>,
    pub(super) limit_reached: std::sync::atomic::AtomicBool,
    cancel_flag: Arc<AtomicU64>,
    version: u64,
    generation: u64,
}

impl TargetLandCoverAcquisition {
    pub(super) fn new(cancel_flag: Arc<AtomicU64>, version: u64, generation: u64) -> Self {
        Self {
            attempted: Default::default(),
            limit_reached: Default::default(),
            cancel_flag,
            version,
            generation,
        }
    }

    fn active(&self) -> bool {
        use crate::engine::download_tracker::{self, DownloadControlState};
        self.cancel_flag.load(Ordering::Relaxed) == self.version
            && download_tracker::is_cancel_generation_current(self.generation)
            && download_tracker::control_state() != DownloadControlState::Offline
    }

    /// Coalesce missing samples in the same degree, across all candidate workers. The
    /// map lock only assigns a completion slot; provider work occupies just that slot.
    pub(super) fn fetch_degree(&self, point: (f64, f64), fetch: impl FnOnce()) -> bool {
        use crate::engine::download_tracker::{self, DownloadTrigger};
        if !self.active() {
            return false;
        }
        let key = (point.0.floor() as i32, point.1.floor() as i32);
        let entry = {
            let mut attempted = self
                .attempted
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(entry) = attempted.get(&key) {
                entry.clone()
            } else if attempted.len() < MAX_TARGET_LAND_COVER_DEGREES {
                attempted.entry(key).or_default().clone()
            } else {
                self.limit_reached.store(true, Ordering::Relaxed);
                return false;
            }
        };
        entry.get_or_init(|| {
            if self.active() {
                download_tracker::with_task_cancellation_at_version(
                    self.cancel_flag.clone(),
                    self.version,
                    || {
                        download_tracker::with_download_generation(self.generation, || {
                            download_tracker::with_download_trigger(
                                DownloadTrigger::SiteFinder,
                                fetch,
                            )
                        });
                    },
                );
            }
        });
        true
    }

    fn acquire_missing(
        &self,
        cover: &crate::engine::landcover::LandCoverManager,
        point: (f64, f64),
    ) -> bool {
        cover.can_fetch_tile_for_point(point.0, point.1)
            && self.fetch_degree(point, || {
                cover.fetch_tile_for_point(point.0, point.1);
            })
    }
}

/// Sample the frozen or cached classes, and acquire missing direct-path cells on demand.
#[expect(
    clippy::too_many_arguments,
    reason = "Share the scan snapshots and cancellation generation across site and target samples"
)]
pub(super) fn sample_land_cover_classes(
    lcm: &crate::engine::landcover::LandCoverManager,
    lc_snapshot: Option<&crate::engine::landcover::LoadedLandCoverSnapshot>,
    target_acquisition: Option<&TargetLandCoverAcquisition>,
    lat1: f64,
    lon1: f64,
    lat2: f64,
    lon2: f64,
    points: usize,
    cancel_flag: &AtomicU64,
    version: u64,
) -> Option<Vec<u8>> {
    let sample_cached = || {
        lcm.generate_class_profile_cached_worker(
            lat1,
            lon1,
            lat2,
            lon2,
            points,
            Some(cancel_flag),
            version,
        )
    };
    let mut classes = if let Some(snapshot) = lc_snapshot {
        snapshot.generate_class_profile(
            (lat1, lon1),
            (lat2, lon2),
            points,
            Some(cancel_flag),
            version,
        )
    } else {
        sample_cached()
    };
    if let Some(acquisition) = target_acquisition
        && classes.contains(&0)
    {
        if lc_snapshot.is_some() {
            classes = sample_cached();
        }
        let mut acquired = false;
        let mut previous_degree = None;
        for (index, &class) in classes.iter().enumerate() {
            if !acquisition.active() {
                break;
            }
            if class != 0 {
                continue;
            }
            let fraction = index as f64 / (points.max(2) - 1) as f64;
            let point = crate::engine::terrain::profile_point((lat1, lon1), (lat2, lon2), fraction);
            let degree = (point.0.floor() as i32, point.1.floor() as i32);
            if previous_degree != Some(degree) && acquisition.acquire_missing(lcm, point) {
                previous_degree = Some(degree);
                acquired = true;
            }
        }
        if acquired {
            classes = sample_cached();
        }
    }
    Some(classes)
}

/// Samples a small grid of points inside the hex to pick the TX origin per
/// `SiteSampleMode`. Falls back to the hex center if no sample is usable or the scan is
/// cancelled. Uses worker terrain lookups, so it must run on a worker.
#[expect(
    clippy::too_many_arguments,
    reason = "Share the scan snapshots and cancellation generation across site and target samples"
)]
pub(super) fn sample_site_origin(
    mode: SiteSampleMode,
    lat: f64,
    lon: f64,
    sf_res: f64,
    lat_to_m: f64,
    lon_to_m: f64,
    tm: &TerrainManager,
    prepared: Option<&crate::engine::terrain::PreparedTerrain>,
    lcm: &crate::engine::landcover::LandCoverManager,
    lc_snapshot: Option<&crate::engine::landcover::LoadedLandCoverSnapshot>,
    target_acquisition: Option<&TargetLandCoverAcquisition>,
    lcc: &crate::engine::landcover::LandCoverConfig,
    cancel_flag: Option<&AtomicU64>,
    active_version: u64,
) -> SiteOrigin {
    let footprint = SiteSamplingFootprint { lat_to_m, lon_to_m };
    let center = SiteOrigin {
        lat,
        lon,
        elev_override: None,
        on_canopy: false,
    };
    if mode == SiteSampleMode::HexCenter {
        return center;
    }

    let mut sum = 0.0;
    let mut count = 0u32;
    let mut best_elev = f64::NEG_INFINITY;
    let mut best = (lat, lon);
    let mut worker = None;

    for (p_lat, p_lon) in footprint.origin_points(lat, lon, sf_res) {
        if cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed) != active_version) {
            return center;
        }
        let sample = sample_elevation_with_prepared(tm, prepared, &mut worker, p_lat, p_lon);
        let mut elev = sample.elevation_m;
        if sample.source == crate::engine::terrain::ElevationSource::Fallback || !elev.is_finite() {
            continue;
        }
        if mode == SiteSampleMode::HexHighestLandCover {
            let class = if let (Some(acquisition), Some(cancel)) = (target_acquisition, cancel_flag)
            {
                sample_land_cover_classes(
                    lcm,
                    lc_snapshot,
                    Some(acquisition),
                    p_lat,
                    p_lon,
                    p_lat,
                    p_lon,
                    1,
                    cancel,
                    active_version,
                )
                .and_then(|classes| classes.first().copied())
                .unwrap_or(0)
            } else if let Some(snapshot) = lc_snapshot {
                snapshot.sample(p_lat, p_lon)
            } else {
                lcm.load_cached_tile_for_point(p_lat, p_lon);
                lcm.generate_class_profile(
                    p_lat,
                    p_lon,
                    p_lat,
                    p_lon,
                    1,
                    cancel_flag,
                    active_version,
                )
                .first()
                .copied()
                .unwrap_or(0)
            };
            // Class 0 means no land-cover data here; skip rather than assume bare ground.
            if class == 0 {
                continue;
            }
            elev += lcc.clutter_height(class);
        }
        sum += elev;
        count += 1;
        if elev > best_elev {
            best_elev = elev;
            best = (p_lat, p_lon);
        }
    }

    if count == 0 {
        return center;
    }

    match mode {
        SiteSampleMode::HexCenter => center,
        SiteSampleMode::HexAverage => SiteOrigin {
            lat,
            lon,
            elev_override: Some(sum / count as f64),
            on_canopy: false,
        },
        SiteSampleMode::HexHighest => SiteOrigin {
            lat: best.0,
            lon: best.1,
            elev_override: Some(best_elev),
            on_canopy: false,
        },
        SiteSampleMode::HexHighestLandCover => SiteOrigin {
            lat: best.0,
            lon: best.1,
            elev_override: Some(best_elev),
            on_canopy: true,
        },
    }
}

/// One projection for every possible origin and its conservative water bounds.
#[derive(Clone, Copy)]
pub(super) struct SiteSamplingFootprint {
    pub(super) lat_to_m: f64,
    pub(super) lon_to_m: f64,
}

impl SiteSamplingFootprint {
    /// Offsets here are physical meters around a site, at the true-ground scale the caller chose
    /// (unlike the fixed grid scale used for cell indexing).
    fn offset(self, lat: f64, lon: f64, dx: f64, dy: f64) -> (f64, f64) {
        let lon = lon + dx / self.lon_to_m;
        let lon = if (-180.0..180.0).contains(&lon) {
            lon
        } else {
            (lon + 180.0).rem_euclid(360.0) - 180.0
        };
        ((lat + dy / self.lat_to_m).clamp(-90.0, 90.0), lon)
    }

    fn origin_points(self, lat: f64, lon: f64, radius: f64) -> impl Iterator<Item = (f64, f64)> {
        // Odd 5 × 5 grid so the center is included. Select only points inside the hex.
        (0..25).filter_map(move |index| {
            let dx = (f64::from(index % 5) / 2.0 - 1.0) * radius;
            let dy = (f64::from(index / 5) / 2.0 - 1.0) * radius;
            (dx.abs() <= 0.866_025_4 * radius && dx.abs() * 0.577_350_3 + dy.abs() <= radius)
                .then(|| self.offset(lat, lon, dx, dy))
        })
    }

    pub(super) fn bounds(self, lat: f64, lon: f64, radius: f64) -> RasterBounds {
        let half_width = radius * 3.0f64.sqrt() / 2.0 / self.lon_to_m;
        let half_height = radius / self.lat_to_m;
        RasterBounds {
            west: lon - half_width,
            east: lon + half_width,
            south: lat - half_height,
            north: lat + half_height,
        }
    }
}

pub(crate) fn site_origin_probe_points(
    center: (f64, f64),
    radius_m: f64,
    scan_mid_lat: f64,
) -> impl Iterator<Item = (f64, f64)> {
    SiteSamplingFootprint {
        lat_to_m: 111_320.0,
        lon_to_m: 111_320.0 * scan_mid_lat.to_radians().cos().max(0.1),
    }
    .origin_points(center.0, center.1, radius_m)
}

/// Extent needed by the full footprints of candidates at the edge of a scan.
pub(crate) fn water_footprint_bounds(bounds: RasterBounds, resolution_m: f64) -> RasterBounds {
    let mid_lat = (bounds.south + bounds.north) * 0.5;
    let scale = SiteSamplingFootprint {
        lat_to_m: 111320.0,
        lon_to_m: 111320.0 * mid_lat.to_radians().cos().max(0.1),
    };
    let southwest = scale.bounds(bounds.south, bounds.west, resolution_m);
    let northeast = scale.bounds(bounds.north, bounds.east, resolution_m);
    RasterBounds {
        west: southwest.west,
        south: southwest.south,
        east: northeast.east,
        north: northeast.north,
    }
}
