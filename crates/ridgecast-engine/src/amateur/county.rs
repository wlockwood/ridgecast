//! U.S. county boundary lookup via Census TIGERweb with local SQLite caching.

use super::models::CountyMatch;
use super::schema::{initialize_database, open_connection, unix_now};
use crate::engine::download_tracker;
use crate::engine::terrain::haversine_distance_m;
use anyhow::{Context, Result, bail};
use rusqlite::params;
use std::collections::HashSet;
use std::path::Path;

const TIGERWEB_COUNTY_URL: &str =
    "https://tigerweb.geo.census.gov/arcgis/rest/services/TIGERweb/State_County/MapServer/1/query";

const MAX_VERTICES_PER_COUNTY: usize = 50_000;
const MAX_COUNTY_NAME_LEN: usize = 64;

/// All 50 U.S. states, DC, and major territories: `(postal_code, full_name, fips_code)`.
const STATES: &[(&str, &str, &str)] = &[
    ("AL", "Alabama", "01"),
    ("AK", "Alaska", "02"),
    ("AZ", "Arizona", "04"),
    ("AR", "Arkansas", "05"),
    ("CA", "California", "06"),
    ("CO", "Colorado", "08"),
    ("CT", "Connecticut", "09"),
    ("DE", "Delaware", "10"),
    ("DC", "District of Columbia", "11"),
    ("FL", "Florida", "12"),
    ("GA", "Georgia", "13"),
    ("HI", "Hawaii", "15"),
    ("ID", "Idaho", "16"),
    ("IL", "Illinois", "17"),
    ("IN", "Indiana", "18"),
    ("IA", "Iowa", "19"),
    ("KS", "Kansas", "20"),
    ("KY", "Kentucky", "21"),
    ("LA", "Louisiana", "22"),
    ("ME", "Maine", "23"),
    ("MD", "Maryland", "24"),
    ("MA", "Massachusetts", "25"),
    ("MI", "Michigan", "26"),
    ("MN", "Minnesota", "27"),
    ("MS", "Mississippi", "28"),
    ("MO", "Missouri", "29"),
    ("MT", "Montana", "30"),
    ("NE", "Nebraska", "31"),
    ("NV", "Nevada", "32"),
    ("NH", "New Hampshire", "33"),
    ("NJ", "New Jersey", "34"),
    ("NM", "New Mexico", "35"),
    ("NY", "New York", "36"),
    ("NC", "North Carolina", "37"),
    ("ND", "North Dakota", "38"),
    ("OH", "Ohio", "39"),
    ("OK", "Oklahoma", "40"),
    ("OR", "Oregon", "41"),
    ("PA", "Pennsylvania", "42"),
    ("RI", "Rhode Island", "44"),
    ("SC", "South Carolina", "45"),
    ("SD", "South Dakota", "46"),
    ("TN", "Tennessee", "47"),
    ("TX", "Texas", "48"),
    ("UT", "Utah", "49"),
    ("VT", "Vermont", "50"),
    ("VA", "Virginia", "51"),
    ("WA", "Washington", "53"),
    ("WV", "West Virginia", "54"),
    ("WI", "Wisconsin", "55"),
    ("WY", "Wyoming", "56"),
    ("AS", "American Samoa", "60"),
    ("GU", "Guam", "66"),
    ("MP", "Northern Mariana Islands", "69"),
    ("PR", "Puerto Rico", "72"),
    ("VI", "U.S. Virgin Islands", "78"),
];

/// Looks up `(postal_code, full_name, fips_code)` by 2-letter postal code or full state name.
pub fn lookup_state(input: &str) -> Option<(&'static str, &'static str, &'static str)> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    STATES.iter().copied().find(|&(code, name, _)| {
        code.eq_ignore_ascii_case(trimmed) || name.eq_ignore_ascii_case(trimmed)
    })
}

/// Looks up `(postal_code, full_name)` by 2-digit FIPS code.
pub fn state_by_fips(fips: &str) -> Option<(&'static str, &'static str)> {
    let trimmed = fips.trim();
    STATES
        .iter()
        .find(|&&(_, _, code)| code == trimmed)
        .map(|&(postal, name, _)| (postal, name))
}

/// Strips optional county-equivalent suffix (`County`, `Co.`, `Parish`, etc.) from `name`.
pub(super) fn strip_county_suffix(input: &str) -> String {
    let trimmed = input.trim();
    let lower = trimmed.to_ascii_lowercase();
    for suffix in [
        " census area",
        " municipality",
        " municipio",
        " borough",
        " parish",
        " county",
        " co.",
        " co",
    ] {
        if lower.ends_with(suffix) && trimmed.len() > suffix.len() {
            return trimmed[..trimmed.len() - suffix.len()].trim().to_string();
        }
    }
    trimmed.to_string()
}

/// Parses an explicit county-scope query such as `"King"`, `"King, WA"`,
/// `"King County, Washington"`, or `"Orleans Parish, LA"`.
pub fn parse_explicit_county_query(input: &str) -> Option<(String, Option<String>)> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if let Some(rest) = trimmed
        .strip_prefix("County of ")
        .or_else(|| trimmed.strip_prefix("county of "))
        .or_else(|| trimmed.strip_prefix("COUNTY OF "))
    {
        rest.trim()
    } else {
        trimmed
    };

    let (raw_name, state_code) = if let Some((left, right)) = normalized.rsplit_once(',') {
        let state = lookup_state(right).map(|(code, _, _)| code.to_string())?;
        (left.trim(), Some(state))
    } else if let Some((left, right)) = normalized.rsplit_once(char::is_whitespace)
        && right.len() == 2
        && right.chars().all(|c| c.is_ascii_alphabetic())
        && let Some((code, _, _)) = lookup_state(right)
    {
        (left.trim(), Some(code.to_string()))
    } else {
        (normalized, None)
    };

    let basename = strip_county_suffix(raw_name);
    if !is_valid_county_basename(&basename) {
        return None;
    }
    Some((basename, state_code))
}

fn is_valid_county_basename(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && trimmed.len() <= MAX_COUNTY_NAME_LEN
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphabetic() || matches!(b, b' ' | b'.' | b'\'' | b'-'))
}

fn normalize_basename(name: &str) -> String {
    strip_county_suffix(name)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn build_tigerweb_where(basename: &str, state_fips: Option<&str>) -> Result<String> {
    let clean = normalize_basename(basename);
    if !is_valid_county_basename(&clean) {
        bail!("Enter a valid U.S. county name (letters, spaces, hyphens, or apostrophes).");
    }
    let escaped = clean.to_ascii_uppercase().replace('\'', "''");
    let mut clause = format!(
        "(UPPER(BASENAME) = '{escaped}' OR UPPER(BASENAME) LIKE '{escaped}%' OR UPPER(NAME) LIKE '{escaped}%')"
    );
    if let Some(fips) = state_fips {
        if fips.len() != 2 || !fips.bytes().all(|b| b.is_ascii_digit()) {
            bail!("Invalid state FIPS code.");
        }
        clause.push_str(&format!(" AND STATE = '{fips}'"));
    }
    Ok(clause)
}

/// Fetches county boundaries from Census TIGERweb. Blocking network call; call from a worker.
pub(super) fn fetch_tigerweb_counties(
    basename: &str,
    state_fips: Option<&str>,
) -> Result<Vec<CountyMatch>> {
    let where_clause = build_tigerweb_where(basename, state_fips)?;
    let _permit = download_tracker::begin_download()
        .context("County lookup requires an online connection for uncached counties.")?;

    let client = reqwest::blocking::Client::builder()
        .user_agent("RidgeCast/0.1 County search")
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .context("could not build an HTTP client for county search")?;

    let response = client
        .get(TIGERWEB_COUNTY_URL)
        .query(&[
            ("where", where_clause.as_str()),
            (
                "outFields",
                "NAME,BASENAME,STATE,COUNTY,GEOID,CENTLAT,CENTLON",
            ),
            ("returnGeometry", "true"),
            ("outSR", "4326"),
            ("geometryPrecision", "4"),
            ("maxAllowableOffset", "0.0015"),
            ("resultRecordCount", "50"),
            ("f", "geojson"),
        ])
        .send()
        .context("could not reach Census TIGERweb county boundary service")?;

    if !response.status().is_success() {
        bail!(
            "Census TIGERweb returned HTTP {} while looking up counties.",
            response.status()
        );
    }
    let body = response
        .bytes()
        .context("could not read Census TIGERweb response")?;
    parse_tigerweb_geojson(&body)
}

/// Safely parses a Census TIGERweb GeoJSON `FeatureCollection` of counties.
pub(super) fn parse_tigerweb_geojson(bytes: &[u8]) -> Result<Vec<CountyMatch>> {
    let root: serde_json::Value = serde_json::from_slice(bytes)
        .context("Census TIGERweb returned invalid GeoJSON for county boundaries")?;
    if root.get("error").is_some() {
        bail!("Census TIGERweb reported an error while looking up counties.");
    }
    let Some(features) = root.get("features").and_then(serde_json::Value::as_array) else {
        return Ok(Vec::new());
    };

    let mut counties = Vec::new();
    for feature in features {
        let Some(props) = feature
            .get("properties")
            .and_then(serde_json::Value::as_object)
        else {
            continue;
        };
        let Some(geometry) = feature
            .get("geometry")
            .and_then(serde_json::Value::as_object)
        else {
            continue;
        };
        let rings = extract_rings(geometry);
        if rings.is_empty() {
            continue;
        }
        let Some((min_lon, max_lon, min_lat, max_lat)) = rings_bounds(&rings) else {
            continue;
        };

        let raw_name = props
            .get("NAME")
            .and_then(serde_json::Value::as_str)
            .or_else(|| props.get("BASENAME").and_then(serde_json::Value::as_str))
            .unwrap_or("")
            .trim();
        if raw_name.is_empty() {
            continue;
        }
        let state_fips = props
            .get("STATE")
            .and_then(json_string_or_number)
            .map(|s| format!("{:0>2}", s.trim()))
            .unwrap_or_default();
        let (state_code, state_name) = state_by_fips(&state_fips).unwrap_or(("", ""));
        let geoid = props
            .get("GEOID")
            .and_then(json_string_or_number)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                let county_fips = props
                    .get("COUNTY")
                    .and_then(json_string_or_number)
                    .unwrap_or_default();
                format!("{state_fips}{county_fips}")
            });
        if geoid.is_empty() {
            continue;
        }

        let cent_lat = props.get("CENTLAT").and_then(json_f64);
        let cent_lon = props.get("CENTLON").and_then(json_f64);
        let (lat, lon) = match (cent_lat, cent_lon) {
            (Some(la), Some(lo))
                if la.is_finite()
                    && lo.is_finite()
                    && (-90.0..=90.0).contains(&la)
                    && (-180.0..=180.0).contains(&lo) =>
            {
                (la, lo)
            }
            _ => ((min_lat + max_lat) * 0.5, (min_lon + max_lon) * 0.5),
        };

        counties.push(CountyMatch {
            geoid,
            name: raw_name.to_string(),
            state_code: state_code.to_string(),
            state_name: state_name.to_string(),
            lat,
            lon,
            min_lon,
            max_lon,
            min_lat,
            max_lat,
            rings,
        });
    }
    Ok(counties)
}

fn json_string_or_number(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn json_f64(value: &serde_json::Value) -> Option<f64> {
    match value {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn extract_rings(geometry: &serde_json::Map<String, serde_json::Value>) -> Vec<Vec<(f64, f64)>> {
    let mut rings = Vec::new();
    let mut total_vertices = 0usize;
    let Some(geom_type) = geometry.get("type").and_then(serde_json::Value::as_str) else {
        return rings;
    };
    let Some(coords) = geometry
        .get("coordinates")
        .and_then(serde_json::Value::as_array)
    else {
        return rings;
    };

    let push_ring =
        |raw_ring: &serde_json::Value, out: &mut Vec<Vec<(f64, f64)>>, total: &mut usize| {
            if *total >= MAX_VERTICES_PER_COUNTY {
                return;
            }
            let Some(points) = raw_ring.as_array() else {
                return;
            };
            let remaining = MAX_VERTICES_PER_COUNTY - *total;
            let mut ring = Vec::with_capacity(points.len().min(remaining));
            for pt in points.iter().take(remaining) {
                let Some(pair) = pt.as_array() else {
                    continue;
                };
                if pair.len() < 2 {
                    continue;
                }
                let (Some(lon), Some(lat)) = (pair[0].as_f64(), pair[1].as_f64()) else {
                    continue;
                };
                if lat.is_finite()
                    && lon.is_finite()
                    && (-90.0..=90.0).contains(&lat)
                    && (-180.0..=180.0).contains(&lon)
                {
                    ring.push((lat, lon));
                }
            }
            if ring.len() >= 3 {
                *total += ring.len();
                out.push(ring);
            }
        };

    match geom_type {
        "Polygon" => {
            for ring in coords {
                push_ring(ring, &mut rings, &mut total_vertices);
            }
        }
        "MultiPolygon" => {
            for polygon in coords {
                if let Some(poly_rings) = polygon.as_array() {
                    for ring in poly_rings {
                        push_ring(ring, &mut rings, &mut total_vertices);
                    }
                }
            }
        }
        _ => {}
    }
    rings
}

fn rings_bounds(rings: &[Vec<(f64, f64)>]) -> Option<(f64, f64, f64, f64)> {
    let mut min_lon = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    let mut min_lat = f64::INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    for &(lat, lon) in rings.iter().flatten() {
        min_lon = min_lon.min(lon);
        max_lon = max_lon.max(lon);
        min_lat = min_lat.min(lat);
        max_lat = max_lat.max(lat);
    }
    (min_lon <= max_lon && min_lat <= max_lat).then_some((min_lon, max_lon, min_lat, max_lat))
}

/// Searches cached county boundaries, falling back to Census TIGERweb when online and no
/// exact cached match exists. Results are ranked by exact name match, then proximity to
/// `reference_points` (bbox-clamped distance first, center distance tie-breaker).
pub fn search_counties(
    database: &Path,
    name: &str,
    state_code: Option<&str>,
    reference_points: &[(f64, f64)],
    limit: usize,
) -> Result<Vec<CountyMatch>> {
    search_counties_with_fetcher(
        database,
        name,
        state_code,
        reference_points,
        limit,
        fetch_tigerweb_counties,
    )
}

pub(super) fn search_counties_with_fetcher(
    database: &Path,
    name: &str,
    state_code: Option<&str>,
    reference_points: &[(f64, f64)],
    limit: usize,
    fetcher: impl FnOnce(&str, Option<&str>) -> Result<Vec<CountyMatch>>,
) -> Result<Vec<CountyMatch>> {
    let basename = normalize_basename(name);
    if !is_valid_county_basename(&basename) {
        bail!("Enter a valid U.S. county name (letters, spaces, hyphens, or apostrophes).");
    }
    let state_fips = if let Some(state) = state_code.filter(|s| !s.trim().is_empty()) {
        let Some((_, _, fips)) = lookup_state(state) else {
            bail!("Unrecognized U.S. state or territory: {state}");
        };
        Some(fips)
    } else {
        None
    };

    let _ = initialize_database(database);
    let mut matches = load_cached_counties(database, &basename, state_fips).unwrap_or_default();
    let target_upper = basename.to_ascii_uppercase();
    let has_exact_cached = matches
        .iter()
        .any(|c| strip_county_suffix(&c.name).to_ascii_uppercase() == target_upper);

    let online = download_tracker::begin_download().is_some();
    let mut fetch_error = None;
    let cache_is_complete = state_fips.is_some() && has_exact_cached;
    if !cache_is_complete && online {
        match fetcher(&basename, state_fips) {
            Ok(fetched) => {
                if !fetched.is_empty() {
                    let _ = cache_counties(database, &fetched);
                }
                matches.extend(fetched);
            }
            Err(err) => {
                fetch_error = Some(err);
            }
        }
    }

    // Deduplicate by GEOID.
    let mut seen = HashSet::new();
    matches.retain(|c| seen.insert(c.geoid.clone()));

    if matches.is_empty() {
        if let Some(err) = fetch_error {
            return Err(err);
        }
        if !online {
            bail!("County lookup requires an online connection for uncached counties.");
        }
        return Ok(Vec::new());
    }

    rank_counties(&mut matches, &target_upper, reference_points);
    matches.truncate(limit);
    Ok(matches)
}

fn load_cached_counties(
    database: &Path,
    basename: &str,
    state_fips: Option<&str>,
) -> Result<Vec<CountyMatch>> {
    let conn = open_connection(database)?;
    let pattern = format!("{basename}%");
    let mut out = Vec::new();
    let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Option<CountyMatch>> {
        let rings_json: String = row.get(11)?;
        let Ok(rings) = serde_json::from_str::<Vec<Vec<(f64, f64)>>>(&rings_json) else {
            return Ok(None);
        };
        if rings.is_empty() {
            return Ok(None);
        }
        Ok(Some(CountyMatch {
            geoid: row.get(0)?,
            name: row.get(1)?,
            state_code: row.get(4)?,
            state_name: row.get(5)?,
            lat: row.get(6)?,
            lon: row.get(7)?,
            min_lon: row.get(8)?,
            max_lon: row.get(9)?,
            min_lat: row.get(10)?,
            max_lat: row.get(12)?,
            rings,
        }))
    };

    if let Some(fips) = state_fips {
        let mut stmt = conn.prepare(
            "SELECT geoid, name, basename, state_fips, state_code, state_name,
                    center_lat, center_lon, min_lon, max_lon, min_lat, rings_json, max_lat
             FROM county_boundary
             WHERE state_fips = ?1
               AND (basename = ?2 COLLATE NOCASE OR basename LIKE ?3 COLLATE NOCASE OR name LIKE ?3 COLLATE NOCASE)
             LIMIT 50",
        )?;
        let rows = stmt.query_map(params![fips, basename, pattern], map_row)?;
        for row in rows.flatten().flatten() {
            out.push(row);
        }
    } else {
        let mut stmt = conn.prepare(
            "SELECT geoid, name, basename, state_fips, state_code, state_name,
                    center_lat, center_lon, min_lon, max_lon, min_lat, rings_json, max_lat
             FROM county_boundary
             WHERE basename = ?1 COLLATE NOCASE OR basename LIKE ?2 COLLATE NOCASE OR name LIKE ?2 COLLATE NOCASE
             LIMIT 50",
        )?;
        let rows = stmt.query_map(params![basename, pattern], map_row)?;
        for row in rows.flatten().flatten() {
            out.push(row);
        }
    }
    Ok(out)
}

fn cache_counties(database: &Path, counties: &[CountyMatch]) -> Result<()> {
    let mut conn = open_connection(database)?;
    let tx = conn.transaction()?;
    let now = unix_now();
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO county_boundary (
                 geoid, name, basename, state_fips, state_code, state_name,
                 center_lat, center_lon, min_lon, max_lon, min_lat, max_lat,
                 rings_json, fetched_at_unix
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(geoid) DO UPDATE SET
                 name = excluded.name,
                 basename = excluded.basename,
                 state_fips = excluded.state_fips,
                 state_code = excluded.state_code,
                 state_name = excluded.state_name,
                 center_lat = excluded.center_lat,
                 center_lon = excluded.center_lon,
                 min_lon = excluded.min_lon,
                 max_lon = excluded.max_lon,
                 min_lat = excluded.min_lat,
                 max_lat = excluded.max_lat,
                 rings_json = excluded.rings_json,
                 fetched_at_unix = excluded.fetched_at_unix",
        )?;
        for county in counties {
            let basename = strip_county_suffix(&county.name);
            let state_fips = lookup_state(&county.state_code)
                .map(|(_, _, fips)| fips)
                .unwrap_or_else(|| county.geoid.get(..2).unwrap_or(""));
            let Ok(rings_json) = serde_json::to_string(&county.rings) else {
                continue;
            };
            let _ = stmt.execute(params![
                county.geoid,
                county.name,
                basename,
                state_fips,
                county.state_code,
                county.state_name,
                county.lat,
                county.lon,
                county.min_lon,
                county.max_lon,
                county.min_lat,
                county.max_lat,
                rings_json,
                now,
            ]);
        }
    }
    tx.commit()?;
    Ok(())
}

fn rank_counties(
    counties: &mut [CountyMatch],
    target_upper: &str,
    reference_points: &[(f64, f64)],
) {
    let bbox_dist = |c: &CountyMatch| -> f64 {
        reference_points
            .iter()
            .map(|&(lat, lon)| {
                let clat = lat.clamp(c.min_lat, c.max_lat);
                let clon = lon.clamp(c.min_lon, c.max_lon);
                haversine_distance_m(lat, lon, clat, clon)
            })
            .min_by(f64::total_cmp)
            .unwrap_or(f64::INFINITY)
    };
    let center_dist = |c: &CountyMatch| -> f64 {
        reference_points
            .iter()
            .map(|&(lat, lon)| haversine_distance_m(lat, lon, c.lat, c.lon))
            .min_by(f64::total_cmp)
            .unwrap_or(f64::INFINITY)
    };
    counties.sort_by(|a, b| {
        let a_exact = strip_county_suffix(&a.name).to_ascii_uppercase() == target_upper;
        let b_exact = strip_county_suffix(&b.name).to_ascii_uppercase() == target_upper;
        b_exact
            .cmp(&a_exact)
            .then_with(|| {
                if reference_points.is_empty() {
                    std::cmp::Ordering::Equal
                } else {
                    bbox_dist(a)
                        .total_cmp(&bbox_dist(b))
                        .then_with(|| center_dist(a).total_cmp(&center_dist(b)))
                }
            })
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.state_code.cmp(&b.state_code))
    });
}
