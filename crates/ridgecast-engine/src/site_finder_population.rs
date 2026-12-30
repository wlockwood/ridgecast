//! Population readiness for candidate scans: does the loaded WorldPop raster
//! actually cover the ground a scan is about to grade?

use crate::engine::terrain::RasterBounds;

#[derive(Debug, PartialEq, Eq)]
pub enum Readiness {
    /// No loaded raster overlaps the evaluated area.
    Missing,
    /// Loaded rasters overlap the area but none covers all of it.
    Partial,
    /// One loaded raster contains the whole area.
    Ready,
}

/// Checks raster extents and approximate country discovery, not pixel validity
/// or exact country boundaries. A COG crossing the antimeridian can have a
/// nearly global rectangle that must not stand in for other known countries.
/// Ordinary extents remain usable outside the incomplete discovery table.
pub fn readiness(bounds: &RasterBounds, rasters: &[(String, RasterBounds)]) -> Readiness {
    let countries = crate::engine::population::country_codes_for_bounds(bounds);
    let mut overlaps = false;
    for (iso3, raster) in rasters {
        // Only use approximate discovery to disambiguate nearly global storage
        // rectangles. It cannot exclude islands from an ordinary country raster.
        let known_country = crate::engine::population::COUNTRY_BOUNDS
            .iter()
            .any(|country| country.iso3 == iso3);
        if raster.east - raster.west > 180.0 && known_country && !countries.contains(&iso3.as_str())
        {
            continue;
        }
        if raster.west <= bounds.west
            && raster.east >= bounds.east
            && raster.south <= bounds.south
            && raster.north >= bounds.north
        {
            return Readiness::Ready;
        }
        overlaps |= raster.west < bounds.east
            && raster.east > bounds.west
            && raster.south < bounds.north
            && raster.north > bounds.south;
    }
    if overlaps {
        Readiness::Partial
    } else {
        Readiness::Missing
    }
}

/// Include receiver locations beyond the candidate viewport. Refinement scans
/// can target points outside the current view, so use their bounds when supplied.
///
/// `visible` is `(west, south, east, north)` in degrees and `points` are `(lat, lon)`. The
/// result is padded by `range_m` (meters): latitude by the fixed 111,320 m per degree, longitude
/// widened by `1 / cos(lat)` at the most poleward edge, floored at 0.001 so it stays finite
/// near the poles. Longitude is not wrapped, so antimeridian-crossing areas are not handled.
pub fn evaluation_bounds(
    visible: (f64, f64, f64, f64),
    points: Option<&[(f64, f64)]>,
    range_m: f64,
) -> RasterBounds {
    let (mut west, mut south, mut east, mut north) = visible;
    if let Some(points) = points.filter(|p| !p.is_empty()) {
        west = f64::INFINITY;
        south = f64::INFINITY;
        east = f64::NEG_INFINITY;
        north = f64::NEG_INFINITY;
        for &(lat, lon) in points {
            west = west.min(lon);
            east = east.max(lon);
            south = south.min(lat);
            north = north.max(lat);
        }
    }
    let lat_margin = range_m.max(0.0) / 111_320.0;
    let extreme_lat = (south.abs().max(north.abs()) + lat_margin).min(90.0);
    let lon_margin = lat_margin / extreme_lat.to_radians().cos().max(0.001);
    RasterBounds {
        west: west - lon_margin,
        east: east + lon_margin,
        south: (south - lat_margin).max(-90.0),
        north: (north + lat_margin).min(90.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rectangle(west: f64, south: f64, east: f64, north: f64) -> RasterBounds {
        RasterBounds {
            west,
            south,
            east,
            north,
        }
    }

    #[test]
    fn unrelated_loaded_country_does_not_make_a_scan_ready() {
        let target = rectangle(140.0, -35.0, 141.0, -34.0);
        let usa = ("USA".into(), rectangle(-125.0, 25.0, -65.0, 50.0));
        assert_eq!(readiness(&target, &[]), Readiness::Missing);
        assert_eq!(readiness(&target, &[usa]), Readiness::Missing);
        let aus = ("AUS".into(), rectangle(110.0, -45.0, 155.0, -10.0));
        assert_eq!(readiness(&target, &[aus]), Readiness::Ready);
    }

    #[test]
    fn a_wide_constrained_raster_does_not_make_another_country_ready() {
        let vienna = rectangle(16.2, 48.1, 16.4, 48.3);
        let usa = ("USA".into(), rectangle(-179.2, 18.4, 180.2, 71.4));
        assert_eq!(readiness(&vienna, &[usa]), Readiness::Missing);
        let austria = ("AUT".into(), rectangle(9.5, 46.3, 17.2, 49.1));
        assert_eq!(readiness(&vienna, &[austria]), Readiness::Ready);
    }

    #[test]
    fn ordinary_loaded_rasters_do_not_require_complete_country_discovery() {
        // Approximate discovery boxes cannot exclude valid islands or other
        // outlying parts of a manually loaded country's raster.
        for (iso3, target, extent) in [
            (
                "DNK",
                rectangle(14.68, 55.08, 14.72, 55.12),
                rectangle(8.0, 54.5, 15.2, 57.8),
            ),
            (
                "PRT",
                rectangle(-25.68, 37.72, -25.64, 37.76),
                rectangle(-31.3, 30.0, -6.1, 42.2),
            ),
            (
                "PRT",
                rectangle(-16.94, 32.63, -16.90, 32.67),
                rectangle(-31.3, 30.0, -6.1, 42.2),
            ),
            (
                "FRA",
                rectangle(-61.55, 16.22, -61.51, 16.26),
                rectangle(-62.0, 14.0, 10.0, 52.0),
            ),
        ] {
            assert_eq!(
                readiness(&target, &[(iso3.into(), extent)]),
                Readiness::Ready,
                "{iso3}: {target:?}"
            );
        }
    }

    #[test]
    fn positive_longitude_aleutians_are_discovered_and_ready() {
        let amchitka = rectangle(179.0, 51.3, 179.2, 51.5);
        assert!(crate::engine::population::country_codes_for_bounds(&amchitka).contains(&"USA"));
        let usa = ("USA".into(), rectangle(-179.2, 18.4, 180.2, 71.4));
        assert_eq!(readiness(&amchitka, &[usa]), Readiness::Ready);
    }

    #[test]
    fn outlying_islands_are_discovered_for_automatic_loading() {
        for (iso3, lat, lon) in [
            ("DNK", 55.10, 14.70),
            ("PRT", 37.74, -25.66),
            ("PRT", 32.65, -16.92),
            ("USA", 51.40, 179.10),
        ] {
            assert_eq!(
                crate::engine::population::country_code_for_point(lat, lon),
                Some(iso3)
            );
            let target = rectangle(lon - 0.02, lat - 0.02, lon + 0.02, lat + 0.02);
            assert!(
                crate::engine::population::country_codes_for_bounds(&target).contains(&iso3),
                "{iso3}: {target:?}"
            );
        }
    }

    #[test]
    fn loaded_new_zealand_population_covers_the_chatham_islands() {
        let waitangi = rectangle(-176.58, -43.975, -176.54, -43.93);
        let nzl = ("NZL".into(), rectangle(-178.9, -53.2, 179.6, -29.2));
        assert_eq!(readiness(&waitangi, &[nzl]), Readiness::Ready);
        let usa = ("USA".into(), rectangle(-179.2, 18.4, 180.2, 71.4));
        assert_eq!(readiness(&waitangi, &[usa]), Readiness::Missing);
    }

    #[test]
    fn loaded_population_covers_supported_non_mainland_territories() {
        for (iso3, lat, lon) in [
            ("ESP", 28.46, -16.25),  // Tenerife
            ("ESP", 28.97, -13.55),  // Lanzarote
            ("ESP", 35.88, -5.32),   // Ceuta
            ("ESP", 35.29, -2.94),   // Melilla
            ("AUS", -31.55, 159.08), // Lord Howe
            ("AUS", -12.19, 96.83),  // Cocos
            ("AUS", -10.42, 105.68), // Christmas Island
        ] {
            let bounds = rectangle(lon - 0.005, lat - 0.005, lon + 0.005, lat + 0.005);
            // Broad COG storage bounds alone must not determine readiness;
            // discovery identifies which country's data can serve this place.
            let raster = (iso3.into(), rectangle(-180.0, -90.0, 180.0, 90.0));
            assert_eq!(
                readiness(&bounds, &[raster]),
                Readiness::Ready,
                "{iso3}: {lat}, {lon}"
            );
        }
    }

    #[test]
    fn a_wide_known_country_raster_is_missing_when_country_discovery_is_empty() {
        let tehran = rectangle(51.3, 35.6, 51.5, 35.8);
        assert!(crate::engine::population::country_codes_for_bounds(&tehran).is_empty());

        for extent in [
            rectangle(-179.2, 18.4, 180.2, 71.4),
            rectangle(-179.2, 18.4, 180.2, 35.7),
        ] {
            let usa = ("USA".into(), extent);
            assert_eq!(readiness(&tehran, &[usa]), Readiness::Missing);
        }
    }

    #[test]
    fn manually_loaded_country_can_be_ready_when_country_discovery_is_empty() {
        let tehran = rectangle(51.3, 35.6, 51.5, 35.8);
        assert!(crate::engine::population::country_codes_for_bounds(&tehran).is_empty());
        let iran = ("IRN".into(), rectangle(44.0, 25.0, 63.5, 40.0));
        assert_eq!(readiness(&tehran, &[iran]), Readiness::Ready);
    }

    #[test]
    fn manually_loaded_country_can_be_partial_when_country_discovery_is_empty() {
        let tehran = rectangle(51.3, 35.6, 51.5, 35.8);
        assert!(crate::engine::population::country_codes_for_bounds(&tehran).is_empty());
        let iran = ("IRN".into(), rectangle(44.0, 25.0, 51.4, 40.0));
        assert_eq!(readiness(&tehran, &[iran]), Readiness::Partial);
    }

    #[test]
    fn a_relevant_known_country_raster_can_be_partial() {
        let seattle = rectangle(-122.4, 47.5, -122.2, 47.7);
        let usa = ("USA".into(), rectangle(-125.0, 25.0, -122.3, 50.0));
        assert_eq!(readiness(&seattle, &[usa]), Readiness::Partial);
    }

    #[test]
    fn manually_loaded_country_outside_discovery_table_can_be_ready() {
        let ljubljana = rectangle(14.4, 46.0, 14.6, 46.1);
        let slovenia = ("SVN".into(), rectangle(13.3, 45.4, 16.6, 46.9));
        assert_eq!(readiness(&ljubljana, &[slovenia]), Readiness::Ready);
    }

    #[test]
    fn coverage_beyond_the_viewport_can_be_only_partially_loaded() {
        let view = (0.1, 0.1, 0.9, 0.9);
        let raster = vec![("TEST".into(), rectangle(0.0, 0.0, 1.0, 1.0))];
        assert_eq!(
            readiness(&evaluation_bounds(view, None, 0.0), &raster),
            Readiness::Ready
        );
        assert_eq!(
            readiness(&evaluation_bounds(view, None, 30_000.0), &raster),
            Readiness::Partial
        );
    }

    #[test]
    fn refinement_uses_its_candidates_instead_of_the_visible_map() {
        let bounds = evaluation_bounds((0.0, 0.0, 1.0, 1.0), Some(&[(45.0, -120.0)]), 1000.0);
        assert!(bounds.west < -120.0 && bounds.east > -120.0);
        assert!(bounds.south < 45.0 && bounds.north > 45.0);
        assert!(bounds.east < -119.0);
    }
}
