//! Reading the world at a point, and along a path between two points.
//!
//! These are the cheapest operations in the headless surface and the ones a
//! caller reaches for first: before asking whether a site is any good, it wants
//! to know how high the ground is, what is growing on it, and how many people
//! live nearby.
//!
//! They are still not free. A point with no cached terrain triggers a tile
//! download of tens of megabytes, so these run on the caller's thread and are
//! expected to be called from a worker, never from something latency-sensitive.

use super::engine::Engine;
use super::session::Bounds;
use crate::engine::landcover::LandCoverClass;
use crate::engine::terrain::ElevationSource;

/// What the land cover says about a place.
#[derive(Clone, Debug, serde::Serialize)]
pub struct LandCoverReport {
    /// Raw class code from the source raster.
    pub class_code: u8,
    /// Human-readable class, e.g. `"Evergreen Forest"`.
    pub class_label: &'static str,
    /// Height of the clutter this class implies, in metres, under the clutter
    /// model currently in force.
    pub clutter_height_m: f64,
    /// How densely that clutter blocks, as a percentage.
    pub clutter_density_percent: f64,
    /// Attenuation the clutter adds per metre traversed, in dB.
    pub clutter_attenuation_db_per_m: f64,
}

/// Everything known about one location.
#[derive(Clone, Debug, serde::Serialize)]
pub struct PointReport {
    pub categorical_provenance: Option<crate::engine::landcover::CategoricalSample>,
    pub lat: f64,
    pub lon: f64,
    /// Bare-earth elevation in metres. Always present: an unavailable tile falls
    /// back to a coarse source rather than failing, which `elevation_source`
    /// discloses.
    pub ground_elevation_m: f64,
    /// Which dataset answered. `Fallback` means no real data was available and
    /// the number should not be trusted.
    pub elevation_source: &'static str,
    /// Whether the elevation came from real data rather than a fallback.
    pub elevation_is_measured: bool,
    /// Land cover, when a tile covers this point.
    pub land_cover: Option<LandCoverReport>,
    /// Top-of-surface elevation from a measured LiDAR surface, when one is
    /// already cached for this point. `None` means no LiDAR has been prepared
    /// here, not that nothing is standing here.
    pub surface_elevation_m: Option<f64>,
    /// Compatibility field: height usable under the selected ground policy.
    /// See lidar_support to distinguish observation, inference and estimation.
    pub measured_obstruction_height_m: Option<f64>,
    /// Raw cached estimate and its support, even when the chosen policy rejects
    /// it. Counts/distances describe evidence, not statistical confidence.
    pub lidar_surface: Option<crate::engine::itm_dsm::MeasuredSurface>,
    /// Also available when a crop contains this point but ground/surface data
    /// cannot produce a numeric obstruction height.
    pub lidar_support: Option<crate::engine::itm_dsm::SupportDiagnostic>,
    /// People per square kilometre, when population data covers this point.
    pub population_density_per_km2: Option<f64>,
}

/// Names an elevation source for a caller weighing how much to trust a number.
fn source_name(source: ElevationSource) -> &'static str {
    match source {
        ElevationSource::LocalDem => "Registered local bare-earth DEM",
        ElevationSource::Us3dep => "USGS 3DEP",
        ElevationSource::Us3depS3 => "USGS 3DEP S3 mirror",
        ElevationSource::Gedtm30 => "GEDTM30 modeled ground",
        ElevationSource::Glo30 => "Copernicus GLO-30",
        ElevationSource::LegacyHgt => "Legacy SRTM",
        ElevationSource::Fallback => "fallback (no data)",
    }
}

/// Reads everything known about one point.
///
/// `population_radius_m` sets the circle the density is averaged over; a point
/// sample of a population raster is noisy, so a radius is required rather than
/// defaulted silently.
pub fn point_report(
    engine: &Engine,
    lat: f64,
    lon: f64,
    population_radius_m: f64,
) -> Result<PointReport, String> {
    validate_coordinate(lat, lon)?;
    let propagation = engine.propagation();

    let sample = engine.terrain().get_elevation_sample_blocking(lat, lon);
    let land_cover_config = engine.land_cover_config();
    let land_cover = engine
        .land_cover()
        .fetch_tile_for_point(lat, lon)
        .map(|tile| {
            let class_code = tile.get_pixel(lat, lon);
            LandCoverReport {
                class_code,
                class_label: LandCoverClass::from_value(class_code).label(),
                clutter_height_m: land_cover_config.clutter_height(class_code),
                clutter_density_percent: land_cover_config.clutter_density(class_code),
                clutter_attenuation_db_per_m: land_cover_config
                    .clutter_attenuation_rate(class_code),
            }
        });

    // Cache-only by design: this must not trigger a point-cloud download, so
    // `None` means "no LiDAR prepared here", not "nothing standing here".
    let measured_surface =
        crate::engine::itm_dsm::cached_surface_at_with_settings(lat, lon, &propagation);

    // A radius under 1 m is raised to 1 m so a zero or negative request still samples a cell.
    let population_density_per_km2 =
        engine
            .population()
            .population_density_in_circle(lat, lon, population_radius_m.max(1.0));

    Ok(PointReport {
        categorical_provenance: engine.land_cover().categorical_sample(lat, lon),
        lat,
        lon,
        ground_elevation_m: sample.elevation_m,
        elevation_source: source_name(sample.source),
        elevation_is_measured: sample.source != ElevationSource::Fallback,
        land_cover,
        surface_elevation_m: measured_surface
            .as_ref()
            .and_then(|surface| surface.dsm_elevation_m),
        measured_obstruction_height_m: measured_surface
            .as_ref()
            .filter(|surface| surface.policy_usable())
            .map(|surface| surface.obstruction_height_m),
        lidar_surface: measured_surface,
        lidar_support: match measured_surface {
            Some(surface) => surface.support,
            None => crate::engine::itm_dsm::cached_support_at_with_settings(lat, lon, &propagation),
        },
        population_density_per_km2,
    })
}

/// One step along a path.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ProfilePoint {
    /// Distance from the start of the path, in metres.
    pub distance_m: f64,
    pub lat: f64,
    pub lon: f64,
    /// Bare-earth elevation in metres.
    pub ground_m: f64,
    /// Clutter height above bare earth in metres, from land cover and any
    /// measured surface.
    pub clutter_m: f64,
    pub class_code: u8,
    pub class_label: &'static str,
}

/// The ground between two points.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ProfileReport {
    pub surface_status: crate::engine::itm_dsm::SurfaceStatus,
    pub distance_m: f64,
    /// Initial great-circle bearing from start to end, in degrees true.
    pub bearing_deg: f64,
    /// Spacing between samples, in metres.
    pub step_m: f64,
    /// Which elevation datasets answered, with the share each contributed.
    pub elevation_sources: String,
    pub highest_point: Option<ProfilePoint>,
    pub points: Vec<ProfilePoint>,
}

/// The largest profile a caller may request.
///
/// A profile is returned in full, so the cap is about the size of the reply as
/// much as the cost of computing it: 2000 samples is a 200 km path at 100 m
/// spacing, well beyond any real radio link.
pub const MAX_PROFILE_SAMPLES: usize = 2_000;

/// Samples the terrain and land cover between two points.
///
/// `samples` of `None` picks a count that gives roughly 30 m spacing, matching
/// the native resolution of the coarsest terrain source, so ridges are not
/// smoothed away by under-sampling. The automatic count is clamped to 10..=600, so spacing
/// is coarser than 30 m beyond about 18 km; pass `samples` explicitly for long paths.
pub fn terrain_profile(
    engine: &Engine,
    from: (f64, f64),
    to: (f64, f64),
    samples: Option<usize>,
) -> Result<ProfileReport, String> {
    terrain_profile_cancellable(
        engine,
        from,
        to,
        samples,
        &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
}

/// Worker-thread form of [`terrain_profile`]; `cancel` is checked before work starts, during
/// surface preparation, and again before the report is assembled.
pub fn terrain_profile_cancellable(
    engine: &Engine,
    from: (f64, f64),
    to: (f64, f64),
    samples: Option<usize>,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<ProfileReport, String> {
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err("profile preparation canceled".into());
    }
    validate_coordinate(from.0, from.1)?;
    validate_coordinate(to.0, to.1)?;
    let propagation = engine.propagation();
    let distance_m = crate::engine::terrain::haversine_distance_m(from.0, from.1, to.0, to.1);
    if distance_m < 1.0 {
        return Err("the two points are the same place; a profile needs a path".to_string());
    }

    let count = match samples {
        Some(requested) => {
            if requested < 2 {
                return Err("a profile needs at least 2 samples".to_string());
            }
            if requested > MAX_PROFILE_SAMPLES {
                return Err(format!(
                    "samples must be {MAX_PROFILE_SAMPLES} or fewer; got {requested}"
                ));
            }
            requested
        }
        None => ((distance_m / 30.0).ceil() as usize).clamp(10, 600),
    };

    let _download_trigger = crate::engine::download_tracker::set_download_trigger(
        crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
    );
    let elevation_samples = engine
        .terrain()
        .generate_profile_samples(from.0, from.1, to.0, to.1, count, None, 0);
    if elevation_samples.len() < 2 {
        return Err("no terrain was available for this path".to_string());
    }

    let land_cover_config = engine.land_cover_config();

    let a = crate::engine::itm_dsm::Site {
        id: 0,
        name: "Profile start".into(),
        lat: from.0,
        lon: from.1,
    };
    let b = crate::engine::itm_dsm::Site {
        id: 1,
        name: "Profile end".into(),
        lat: to.0,
        lon: to.1,
    };
    // A single link spanning the whole path, so the measured-surface overlays (LiDAR) that
    // would apply to a real link also shape this profile's clutter.
    let plan = crate::engine::itm_dsm::SurfacePlan::new(
        &[a.clone(), b.clone()],
        &[crate::engine::itm_dsm::PlannedLink {
            a,
            b,
            obstructable_spans: vec![(0.0, 1.0)],
        }],
        engine.land_cover(),
        &propagation,
        cancel,
    );
    let context = plan
        .prepare(cancel, true)
        .ok_or("profile preparation canceled")?;
    let classes = if land_cover_config.enabled {
        engine.land_cover().generate_class_profile(
            from.0,
            from.1,
            to.0,
            to.1,
            elevation_samples.len(),
            None,
            0,
        )
    } else {
        vec![0; elevation_samples.len()]
    };

    let categorical: Vec<_> = classes
        .iter()
        .map(|class| land_cover_config.clutter_height(*class))
        .collect();
    let clutter = crate::engine::itm_dsm::compose_clutter_profile_with_policy(
        &categorical,
        &classes,
        from,
        to,
        context.overlays(),
        context.settings().itm_dsm.ground_policy,
    );
    let surface_status = context.status(from, to, elevation_samples.len());

    let step_m = distance_m / (elevation_samples.len() - 1) as f64;
    let bearing = crate::graph::models::bearing_deg(from.0, from.1, to.0, to.1);
    let bearing_rad = bearing.to_radians();
    let last = elevation_samples.len() - 1;

    let points: Vec<ProfilePoint> = elevation_samples
        .iter()
        .enumerate()
        .map(|(index, sample)| {
            let along_m = step_m * index as f64;
            // Interpolating the endpoints exactly keeps a caller's own
            // coordinates recognisable in the reply.
            let (lat, lon) = if index == 0 {
                from
            } else if index == last {
                to
            } else {
                crate::engine::terrain::geodesic_destination(from.0, from.1, bearing_rad, along_m)
            };
            let class_code = classes.get(index).copied().unwrap_or(0);
            ProfilePoint {
                distance_m: along_m,
                lat,
                lon,
                ground_m: sample.elevation_m,
                clutter_m: clutter[index],
                class_code,
                class_label: LandCoverClass::from_value(class_code).label(),
            }
        })
        .collect();

    let highest_point = points
        .iter()
        .max_by(|left, right| left.ground_m.total_cmp(&right.ground_m))
        .cloned();

    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err("profile preparation canceled".into());
    }
    Ok(ProfileReport {
        surface_status,
        distance_m,
        bearing_deg: bearing,
        step_m,
        elevation_sources: crate::engine::terrain::summarize_sources(
            &elevation_samples,
            engine.terrain().config().three_dep_target_resolution_m,
        ),
        highest_point,
        points,
    })
}

/// Rejects coordinates that cannot name a place on Earth.
///
/// Worth doing explicitly: a language model transposing latitude and longitude
/// is a common failure, and `(-122.3, 47.6)` would otherwise be answered with
/// plausible-looking fallback elevations for a point in the South Atlantic.
pub fn validate_coordinate(lat: f64, lon: f64) -> Result<(), String> {
    if !lat.is_finite() || !lon.is_finite() {
        return Err("latitude and longitude must be finite numbers".to_string());
    }
    if !(-90.0..=90.0).contains(&lat) {
        return Err(format!(
            "latitude must lie within -90..90; got {lat}. If this was meant as a longitude, the \
             two may be transposed."
        ));
    }
    if !(-180.0..=180.0).contains(&lon) {
        return Err(format!("longitude must lie within -180..180; got {lon}"));
    }
    Ok(())
}

/// How much terrain a bounded operation would have to fetch before it can run.
#[derive(Clone, Debug, serde::Serialize)]
pub struct TerrainReadiness {
    pub bounds: Bounds,
    /// Tiles still to be requested, grouped by source resolution. Empty means
    /// everything needed is already cached.
    pub needed_tiles: Vec<NeededTiles>,
    pub total_needed_tiles: usize,
    /// Whether the area can be worked on without downloading anything.
    pub ready_offline: bool,
    /// When set, the count is a lower bound: more tiles may be requested once
    /// the scan is under way.
    pub estimate_is_capped: bool,
    /// The same finding in one sentence, ready to relay to a person.
    pub summary: String,
}

/// Tiles needed at one source resolution.
#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct NeededTiles {
    pub resolution_m: f64,
    pub count: usize,
}

/// Estimates the terrain a scan over `bounds` would need.
///
/// Worth calling before starting a scan: a caller can tell the person "this will
/// download 400 more tiles first" instead of appearing to hang. The count is
/// what is *missing*, so an empty result means the area is ready offline.
///
/// `cancel` follows the job convention: the scan runs while it holds `ACTIVE`, and any other
/// value makes this return `Err("cancelled")`.
pub fn terrain_readiness(
    engine: &Engine,
    bounds: Bounds,
    cancel: &std::sync::atomic::AtomicU64,
) -> Result<TerrainReadiness, String> {
    bounds.validate()?;
    // Walking the tile index over a large extent is itself slow enough to want
    // interrupting, which is why the engine only offers the cancellable form.
    let estimate = engine
        .terrain()
        .estimate_site_finder_terrain_cancellable(
            bounds_to_raster(bounds),
            cancel,
            crate::repeater_path::ACTIVE,
        )
        .ok_or_else(|| "cancelled".to_string())?;
    let needed_tiles: Vec<NeededTiles> = estimate
        .requirements
        .iter()
        .filter(|requirement| requirement.count > 0)
        .map(|requirement| NeededTiles {
            resolution_m: requirement.resolution_m,
            count: requirement.count,
        })
        .collect();
    let total_needed_tiles = estimate.total_tiles();
    Ok(TerrainReadiness {
        bounds,
        needed_tiles,
        total_needed_tiles,
        ready_offline: total_needed_tiles == 0,
        estimate_is_capped: estimate.capped,
        summary: estimate.site_finder_message(),
    })
}

fn bounds_to_raster(bounds: Bounds) -> crate::engine::terrain::RasterBounds {
    crate::engine::terrain::RasterBounds {
        west: bounds.min_lon,
        south: bounds.min_lat,
        east: bounds.max_lon,
        north: bounds.max_lat,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transposed_coordinates_are_rejected_with_a_hint() {
        let error = validate_coordinate(-122.3, 47.6).unwrap_err();
        assert!(error.contains("transposed"), "{error}");
    }

    #[test]
    fn a_valid_coordinate_passes() {
        validate_coordinate(47.6, -122.3).unwrap();
        validate_coordinate(-90.0, 180.0).unwrap();
        validate_coordinate(90.0, -180.0).unwrap();
    }

    #[test]
    fn a_non_finite_coordinate_is_rejected() {
        assert!(validate_coordinate(f64::NAN, 0.0).is_err());
        assert!(validate_coordinate(0.0, f64::INFINITY).is_err());
    }

    #[test]
    fn an_out_of_range_longitude_is_rejected() {
        assert!(validate_coordinate(47.6, 181.0).is_err());
        assert!(validate_coordinate(47.6, -181.0).is_err());
    }

    #[test]
    fn every_elevation_source_has_a_name() {
        for source in [
            ElevationSource::Us3dep,
            ElevationSource::Us3depS3,
            ElevationSource::Glo30,
            ElevationSource::LegacyHgt,
            ElevationSource::Fallback,
        ] {
            assert!(!source_name(source).is_empty());
        }
        // The fallback must say so: a caller decides whether to trust the number
        // from this string.
        assert!(source_name(ElevationSource::Fallback).contains("no data"));
    }
}
