//! Real-data checks, deliberately independent of downloads and user caches.

use super::{PopulationManager, PopulationTile};
use crate::engine::site_finder::{hex_to_latlon_global, latlon_to_hex_global};

/// One row of `tests/fixtures/population/cities.json`: a cropped city raster, the 2020 Census
/// count, the raster's own pixel total, and the number of non-NoData pixels.
#[derive(serde::Deserialize)]
struct CityFixture {
    name: String,
    fixture: String,
    census_population: f64,
    raster_population: f64,
    valid_pixels: usize,
}

/// Loads the named fixture through the real cache-load path (copied under the USA constrained
/// filename into a scratch cache) and hands it to `check`.
fn with_city(name: &str, check: impl FnOnce(&CityFixture, &PopulationManager, &PopulationTile)) {
    let cities: Vec<CityFixture> = serde_json::from_str(include_str!(
        "../../../../../tests/fixtures/population/cities.json"
    ))
    .expect("city fixture metadata");
    let city = cities
        .iter()
        .find(|city| city.fixture == format!("{name}.tif"))
        .expect("named city fixture");
    let scratch = tempfile::tempdir().expect("isolated population cache");
    let source = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .join("tests/fixtures/population")
        .join(&city.fixture);
    std::fs::copy(
        source,
        scratch.path().join("usa_ppp_2020_UNadj_constrained.tif"),
    )
    .expect("copy city raster");
    // An empty source list makes an accidental download impossible.
    let manager = PopulationManager::with_sources(Some(scratch.path().to_path_buf()), vec![]);
    let tile = manager
        .fetch_tile_for_country("USA")
        .expect("load city raster through production cache path");
    check(city, &manager, &tile);
}

/// Asserts `actual` is within `tolerance` (a fraction) of `expected`.
fn assert_population(
    city: &CityFixture,
    context: &str,
    actual: f64,
    expected: f64,
    tolerance: f64,
) {
    let relative_error = (actual - expected).abs() / expected;
    assert!(
        actual.is_finite() && relative_error <= tolerance,
        "{} {context}: expected {expected:.3}, got {actual:.3} ({:.2}% error; limit {:.2}%)",
        city.name,
        relative_error * 100.0,
        tolerance * 100.0,
    );
}

/// `(lat, lon)` of every pixel centre, row-major from the north-west corner.
fn pixel_centers(tile: &PopulationTile) -> Vec<(f64, f64)> {
    let dy = (tile.max_lat - tile.min_lat) / f64::from(tile.height);
    let dx = (tile.max_lon - tile.min_lon) / f64::from(tile.width);
    (0..tile.height)
        .flat_map(|row| {
            (0..tile.width).map(move |col| {
                (
                    tile.max_lat - (f64::from(row) + 0.5) * dy,
                    tile.min_lon + (f64::from(col) + 0.5) * dx,
                )
            })
        })
        .collect()
}

/// Centers of the global-grid hexes of side `resolution_m` that fall inside the tile; the
/// two-cell margin around the corner hexes makes sure edge hexes are not missed.
fn global_hex_centers(tile: &PopulationTile, resolution_m: f64) -> Vec<(f64, f64)> {
    let corners = [
        (tile.min_lat, tile.min_lon),
        (tile.min_lat, tile.max_lon),
        (tile.max_lat, tile.min_lon),
        (tile.max_lat, tile.max_lon),
    ]
    .map(|(lat, lon)| latlon_to_hex_global(lat, lon, resolution_m));
    let min_q = corners.iter().map(|&(q, _)| q).min().unwrap() - 2;
    let max_q = corners.iter().map(|&(q, _)| q).max().unwrap() + 2;
    let min_r = corners.iter().map(|&(_, r)| r).min().unwrap() - 2;
    let max_r = corners.iter().map(|&(_, r)| r).max().unwrap() + 2;
    (min_r..=max_r)
        .flat_map(|r| {
            (min_q..=max_q)
                .map(move |q| hex_to_latlon_global(q, r, resolution_m))
                .filter(|&(lat, lon)| tile.contains(lat, lon))
        })
        .collect()
}

fn check_raster_and_area_samples(name: &str) {
    with_city(name, |city, manager, tile| {
        let centers = pixel_centers(tile);
        let raw_total = tile.sum_centers(&centers);
        assert_population(city, "pixel total", raw_total, city.raster_population, 1e-9);
        // Model/boundary/vintage differences are separate from arithmetic error.
        assert_population(city, "2020 Census", raw_total, city.census_population, 0.10);

        let dx = (tile.max_lon - tile.min_lon) / f64::from(tile.width);
        let dy = (tile.max_lat - tile.min_lat) / f64::from(tile.height);
        let samples: Vec<_> = centers
            .iter()
            .map(|&(lat, lon)| {
                let area_m2 = dx * dy * 111_320.0_f64.powi(2) * lat.to_radians().cos();
                (lat, lon, area_m2)
            })
            .collect();
        assert_population(
            city,
            "area-weighted pixel total",
            manager.sum_population_from_area_weighted_samples(&samples),
            city.raster_population,
            1e-9,
        );
        let quarter_samples: Vec<_> = samples
            .iter()
            .flat_map(|&(lat, lon, area)| [(lat, lon, area / 4.0); 4])
            .collect();
        assert_population(
            city,
            "subdivided sample total",
            manager.sum_population_from_area_weighted_samples(&quarter_samples),
            city.raster_population,
            1e-9,
        );
    });
}

fn check_hex_population(name: &str) {
    with_city(name, |city, manager, tile| {
        // Coarser cells sample fewer pixels in a spatially uneven real city.
        for (resolution_m, tolerance) in [(25.0, 0.02), (50.0, 0.03), (100.0, 0.08)] {
            let centers = global_hex_centers(tile, resolution_m);
            let population =
                manager.sum_population_from_centers_with_resolution(&centers, resolution_m);
            assert_population(
                city,
                &format!("{resolution_m} m map hexes"),
                population,
                city.raster_population,
                tolerance,
            );
            assert_population(
                city,
                "hex estimate vs Census",
                population,
                city.census_population,
                0.10,
            );
            if resolution_m == 50.0 {
                assert_population(
                    city,
                    "default 50 m resolution",
                    manager.sum_population_from_centers(&centers),
                    population,
                    1e-9,
                );
            }
        }
    });
}

fn check_density(name: &str) {
    with_city(name, |city, manager, tile| {
        let lat = (tile.min_lat + tile.max_lat) / 2.0;
        let lon = (tile.min_lon + tile.max_lon) / 2.0;
        let dx = (tile.max_lon - tile.min_lon) / f64::from(tile.width);
        let dy = (tile.max_lat - tile.min_lat) / f64::from(tile.height);
        // Enclose the entire crop; only valid city pixels form the denominator.
        let radius_m = (tile.max_lat - tile.min_lat + tile.max_lon - tile.min_lon) * 111_320.0;
        let sampled_area_km2 =
            city.valid_pixels as f64 * dx * dy * 111_320.0_f64.powi(2) * lat.to_radians().cos()
                / 1e6;
        let density = manager
            .population_density_in_circle(lat, lon, radius_m)
            .expect("city has valid population pixels");
        assert_population(
            city,
            "density over valid pixels",
            density,
            city.raster_population / sampled_area_km2,
            1e-9,
        );
    });
}

#[test]
fn boulder_raster_population_matches_2020_census() {
    check_raster_and_area_samples("boulder");
}

#[test]
fn olympia_raster_population_matches_2020_census() {
    check_raster_and_area_samples("olympia");
}

#[test]
fn burlington_raster_population_matches_2020_census() {
    check_raster_and_area_samples("burlington");
}

#[test]
fn boulder_map_population_is_stable_across_resolutions() {
    check_hex_population("boulder");
}

#[test]
fn olympia_map_population_is_stable_across_resolutions() {
    check_hex_population("olympia");
}

#[test]
fn burlington_map_population_is_stable_across_resolutions() {
    check_hex_population("burlington");
}

#[test]
fn boulder_density_excludes_nodata() {
    check_density("boulder");
}

#[test]
fn olympia_density_excludes_nodata() {
    check_density("olympia");
}

#[test]
fn burlington_density_excludes_nodata() {
    check_density("burlington");
}
