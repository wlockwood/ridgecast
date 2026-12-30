//! Advanced search: coordinates, callsigns, names and locations.

use super::geocode::geocode_external_census;
use super::models::{AdvancedSearchQuery, HamCallsignMatch, LocationMatch, SearchResult};
use super::omni::{
    coordinate_zoom_for_input, looks_like_callsign, parse_single_line_address,
    rank_results_by_proximity,
};
use super::schema::open_connection;
use crate::engine::download_tracker;
use crate::engine::terrain::haversine_distance_m;
use anyhow::{Context, Result};
use rusqlite::params;
use std::path::Path;

/// Parses a geographic "lat, lon" pair (comma and/or space separated).
fn parse_latlon(input: &str) -> Option<(f64, f64)> {
    let mut parts = input
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty());
    let lat = parts.next()?.parse::<f64>().ok()?;
    let lon = parts.next()?.parse::<f64>().ok()?;
    (parts.next().is_none() && (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon))
        .then_some((lat, lon))
}

/// Approximate geographic centre and a suitable map zoom for a two-letter state or DC code, or
/// `None` if unrecognised.
pub fn get_state_location(state: &str) -> Option<LocationMatch> {
    let s = state.trim().to_uppercase();
    let (lat, lon, zoom) = match s.as_str() {
        "AL" => (32.806671, -86.791130, 7.0),
        "AK" => (61.370716, -152.404419, 5.0),
        "AZ" => (33.729759, -111.431221, 7.0),
        "AR" => (34.969704, -92.373123, 7.0),
        "CA" => (36.116203, -119.681564, 6.0),
        "CO" => (39.059811, -105.311104, 7.0),
        "CT" => (41.597782, -72.755371, 9.0),
        "DE" => (39.318523, -75.507141, 9.0),
        "DC" => (38.897438, -77.026817, 12.0),
        "FL" => (27.766279, -81.686783, 7.0),
        "GA" => (33.040619, -83.643074, 7.0),
        "HI" => (21.094318, -157.498337, 7.0),
        "ID" => (44.240459, -114.478828, 6.0),
        "IL" => (40.349457, -88.986137, 7.0),
        "IN" => (39.849426, -86.258278, 7.0),
        "IA" => (42.011539, -93.210526, 7.0),
        "KS" => (38.526600, -96.726486, 7.0),
        "KY" => (37.668140, -84.670067, 7.0),
        "LA" => (31.169546, -91.867805, 7.0),
        "ME" => (44.693947, -69.381927, 7.0),
        "MD" => (39.063946, -76.802101, 8.0),
        "MA" => (42.230171, -71.530106, 8.0),
        "MI" => (43.326618, -84.536095, 7.0),
        "MN" => (45.694454, -93.900192, 7.0),
        "MS" => (32.741646, -89.678696, 7.0),
        "MO" => (38.456085, -92.288368, 7.0),
        "MT" => (46.921925, -110.454353, 6.0),
        "NE" => (41.125370, -98.268082, 7.0),
        "NV" => (38.313515, -117.055374, 7.0),
        "NH" => (43.452492, -71.563896, 8.0),
        "NJ" => (40.298904, -74.521011, 8.0),
        "NM" => (34.840515, -106.248482, 7.0),
        "NY" => (42.165726, -74.948051, 7.0),
        "NC" => (35.630066, -79.806419, 7.0),
        "ND" => (47.528912, -99.784012, 7.0),
        "OH" => (40.388783, -82.764915, 7.0),
        "OK" => (35.565342, -96.928917, 7.0),
        "OR" => (44.572021, -122.070938, 7.0),
        "PA" => (40.590752, -77.209755, 7.0),
        "RI" => (41.680893, -71.511780, 9.0),
        "SC" => (33.856892, -80.945007, 7.0),
        "SD" => (44.299782, -99.438828, 7.0),
        "TN" => (35.747845, -86.692345, 7.0),
        "TX" => (31.054487, -97.563461, 6.0),
        "UT" => (40.150032, -111.862434, 7.0),
        "VT" => (44.045876, -72.710686, 8.0),
        "VA" => (37.769337, -78.169968, 7.0),
        "WA" => (47.400902, -121.490494, 7.0),
        "WV" => (38.491226, -80.954453, 7.0),
        "WI" => (44.268543, -89.616508, 7.0),
        "WY" => (42.755966, -107.302490, 7.0),
        _ => return None,
    };
    Some(LocationMatch {
        label: format!("State: {}", s),
        description: "State Center".to_string(),
        lat,
        lon,
        zoom: Some(zoom),
    })
}

/// Runs the advanced search: a coordinate, local license matches, cached or Census locations.
///
/// Callsign or name criteria search licenses only (`*` is a wildcard; callsigns match as a
/// prefix, other text anywhere). Otherwise address, city, state and ZIP are looked up in cached
/// geocodes, the ZIP centroid, the state centre, and, when an address or city is given and
/// downloads are allowed, the Census geocoder. `limit` caps each
/// SQL query, not the combined result. Database errors in the optional lookups are skipped
/// rather than returned. Call from a worker.
pub fn search_advanced(
    database: &Path,
    query: &AdvancedSearchQuery,
    limit: usize,
) -> Result<Vec<SearchResult>> {
    search_advanced_ranked(database, query, limit, &[])
}

/// Runs the advanced search and prioritizes multiple matches closest to `reference_points`.
pub fn search_advanced_ranked(
    database: &Path,
    query: &AdvancedSearchQuery,
    limit: usize,
    reference_points: &[(f64, f64)],
) -> Result<Vec<SearchResult>> {
    search_advanced_with_geocoder_ranked(
        database,
        query,
        limit,
        reference_points,
        geocode_external_census,
    )
}

/// Searches the explicit FCC scope using a single free-form callsign/name field and an
/// optional single-line location filter, ranked by proximity to `reference_points`.
pub fn search_fcc_freeform(
    database: &Path,
    term: &str,
    location_filter: &str,
    limit: usize,
    reference_points: &[(f64, f64)],
) -> Result<Vec<SearchResult>> {
    let trimmed = term.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut query = parse_single_line_address(location_filter);
    if looks_like_callsign(trimmed) || (trimmed.ends_with('*') && !trimmed.contains(' ')) {
        query.callsign = trimmed.to_string();
    } else {
        query.name = trimmed.to_string();
    }
    search_advanced_with_geocoder_ranked(database, &query, limit, reference_points, |_| Vec::new())
}

#[cfg(test)]
pub(super) fn search_advanced_with_geocoder(
    database: &Path,
    query: &AdvancedSearchQuery,
    limit: usize,
    geocoder: impl FnOnce(&AdvancedSearchQuery) -> Vec<LocationMatch>,
) -> Result<Vec<SearchResult>> {
    search_advanced_with_geocoder_ranked(database, query, limit, &[], geocoder)
}

pub(super) fn search_advanced_with_geocoder_ranked(
    database: &Path,
    query: &AdvancedSearchQuery,
    limit: usize,
    reference_points: &[(f64, f64)],
    geocoder: impl FnOnce(&AdvancedSearchQuery) -> Vec<LocationMatch>,
) -> Result<Vec<SearchResult>> {
    let mut results = Vec::new();
    let sql_limit = if reference_points.is_empty() {
        limit
    } else {
        (limit.saturating_mul(10)).clamp(limit, 500)
    };

    let has_ham_criteria = !query.callsign.trim().is_empty() || !query.name.trim().is_empty();

    if !query.latlon.trim().is_empty() {
        let (lat, lon) = parse_latlon(&query.latlon).context(
            "Enter a decimal latitude from −90 to 90 and longitude from −180 to 180, such as 47.6, -122.3.",
        )?;
        results.push(SearchResult::Location(LocationMatch {
            label: format!("Coordinate: {:.4}, {:.4}", lat, lon),
            description: "Map Coordinates".to_string(),
            lat,
            lon,
            zoom: Some(coordinate_zoom_for_input(&query.latlon)),
        }));
    }

    if has_ham_criteria && let Ok(conn) = open_connection(database) {
        let mut sql = "SELECT l.uls_id, l.callsign, l.status, l.operator_class, l.entity_name,
                    COALESCE(a.street, ''), COALESCE(a.city, ''),
                    COALESCE(a.state, ''), COALESCE(a.zip, ''),
                    g.lat, g.lon, COALESCE(g.quality, '')
             FROM license l
             LEFT JOIN address a ON a.address_id = l.address_id
             LEFT JOIN geocode g ON g.address_id = l.address_id
             WHERE 1=1"
            .to_string();

        let mut params_vec: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        let mut p_idx = 1;

        if !query.callsign.trim().is_empty() {
            sql.push_str(&format!(" AND l.callsign LIKE ?{} COLLATE NOCASE", p_idx));
            let s = query.callsign.trim().replace('*', "%");
            let s = if s.contains('%') { s } else { format!("{s}%") };
            params_vec.push(Box::new(s));
            p_idx += 1;
        }

        if !query.name.trim().is_empty() {
            sql.push_str(&format!(" AND l.entity_name LIKE ?{p_idx} COLLATE NOCASE"));
            let s = query.name.trim().replace('*', "%");
            let s = if s.contains('%') { s } else { format!("%{s}%") };
            params_vec.push(Box::new(s));
            p_idx += 1;
        }

        for (column, term) in [("a.street", &query.address), ("a.city", &query.city)] {
            if term.trim().is_empty() {
                continue;
            }
            if column == "a.street"
                && query.city.trim().is_empty()
                && query.state.trim().is_empty()
                && query.zip.trim().is_empty()
            {
                sql.push_str(&format!(
                    " AND (a.street LIKE ?{p_idx} COLLATE NOCASE OR a.city LIKE ?{p_idx} COLLATE NOCASE)"
                ));
            } else {
                sql.push_str(&format!(" AND {column} LIKE ?{p_idx} COLLATE NOCASE"));
            }
            let s = term.trim().replace('*', "%");
            let s = if s.contains('%') { s } else { format!("%{s}%") };
            params_vec.push(Box::new(s));
            p_idx += 1;
        }

        if !query.state.trim().is_empty() {
            sql.push_str(&format!(" AND a.state = ?{p_idx} COLLATE NOCASE"));
            params_vec.push(Box::new(query.state.trim().to_uppercase()));
            p_idx += 1;
        }

        if !query.zip.trim().is_empty() {
            sql.push_str(&format!(" AND a.zip = ?{p_idx}"));
            params_vec.push(Box::new(query.zip.trim().to_string()));
        }

        sql.push_str(&format!(
            " ORDER BY l.callsign COLLATE NOCASE LIMIT {sql_limit}"
        ));

        let p_refs: Vec<&dyn rusqlite::ToSql> = params_vec.iter().map(|p| p.as_ref()).collect();

        if let Ok(mut stmt) = conn.prepare(&sql)
            && let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(p_refs), |row| {
                Ok(HamCallsignMatch {
                    uls_id: row.get(0)?,
                    callsign: row.get(1)?,
                    status: row.get(2)?,
                    operator_class: row.get(3)?,
                    entity_name: row.get(4)?,
                    street: row.get(5)?,
                    city: row.get(6)?,
                    state: row.get(7)?,
                    zip: row.get(8)?,
                    lat: row.get(9)?,
                    lon: row.get(10)?,
                    location_quality: row.get(11)?,
                })
            })
        {
            for row in rows.flatten() {
                results.push(SearchResult::Ham(row));
            }
        }
    }

    if !has_ham_criteria {
        let has_loc_fields = !query.address.trim().is_empty()
            || !query.city.trim().is_empty()
            || !query.state.trim().is_empty()
            || !query.zip.trim().is_empty();

        if has_loc_fields {
            if let Ok(conn) = open_connection(database) {
                let mut sql = "SELECT DISTINCT a.street, a.city, a.state, a.zip, g.lat, g.lon
                               FROM address a
                               JOIN geocode g ON g.address_id = a.address_id
                               WHERE 1=1"
                    .to_string();
                let mut params_vec: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
                let mut p_idx = 1;
                let city_only_query = query.address.trim().is_empty()
                    && !query.city.trim().is_empty()
                    && query.zip.trim().is_empty();
                let freeform_address = !query.address.trim().is_empty()
                    && query.city.trim().is_empty()
                    && query.state.trim().is_empty()
                    && query.zip.trim().is_empty();

                if !query.address.trim().is_empty() {
                    if freeform_address {
                        sql.push_str(&format!(
                            " AND (a.street LIKE ?{p_idx} COLLATE NOCASE OR a.city LIKE ?{p_idx} COLLATE NOCASE)"
                        ));
                    } else {
                        sql.push_str(&format!(" AND a.street LIKE ?{p_idx} COLLATE NOCASE"));
                    }
                    let s = format!("%{}%", query.address.trim());
                    params_vec.push(Box::new(s));
                    p_idx += 1;
                }
                if !query.city.trim().is_empty() {
                    sql.push_str(&format!(" AND a.city LIKE ?{p_idx} COLLATE NOCASE"));
                    let s = format!("%{}%", query.city.trim());
                    params_vec.push(Box::new(s));
                    p_idx += 1;
                }
                if !query.state.trim().is_empty() {
                    sql.push_str(&format!(" AND a.state = ?{p_idx} COLLATE NOCASE"));
                    params_vec.push(Box::new(query.state.trim().to_uppercase()));
                    p_idx += 1;
                }
                if !query.zip.trim().is_empty() {
                    sql.push_str(&format!(" AND a.zip = ?{p_idx}"));
                    params_vec.push(Box::new(query.zip.trim().to_string()));
                }

                sql.push_str(&format!(" LIMIT {sql_limit}"));
                let p_refs: Vec<&dyn rusqlite::ToSql> =
                    params_vec.iter().map(|p| p.as_ref()).collect();

                if let Ok(mut stmt) = conn.prepare(&sql)
                    && let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(p_refs), |row| {
                        let street: String = row.get(0)?;
                        let city: String = row.get(1)?;
                        let state: String = row.get(2)?;
                        let zip: String = row.get(3)?;
                        let lat: f64 = row.get(4)?;
                        let lon: f64 = row.get(5)?;
                        Ok((street, city, state, zip, lat, lon))
                    })
                {
                    let zoom = if city_only_query { 11.5 } else { 16.0 };
                    for (street, city, state, zip, lat, lon) in rows.flatten() {
                        let locality = [city.as_str(), state.as_str(), zip.as_str()]
                            .into_iter()
                            .filter(|part| !part.trim().is_empty())
                            .collect::<Vec<_>>()
                            .join(" ");
                        let label = [street.as_str(), locality.as_str()]
                            .into_iter()
                            .filter(|part| !part.trim().is_empty())
                            .collect::<Vec<_>>()
                            .join(", ");
                        results.push(SearchResult::Location(LocationMatch {
                            label,
                            description: "Cached Location".to_string(),
                            lat,
                            lon,
                            zoom: Some(zoom),
                        }));
                    }
                }
            }

            if !query.zip.trim().is_empty()
                && let Ok(conn) = open_connection(database)
            {
                let mut stmt = conn.prepare("SELECT lat, lon FROM zip_centroid WHERE zip = ?1")?;
                if let Ok(mut rows) = stmt.query(params![query.zip.trim()])
                    && let Ok(Some(row)) = rows.next()
                {
                    let lat: f64 = row.get(0)?;
                    let lon: f64 = row.get(1)?;
                    results.push(SearchResult::Location(LocationMatch {
                        label: format!("ZIP Code: {}", query.zip.trim()),
                        description: "Zip Center".to_string(),
                        lat,
                        lon,
                        zoom: Some(12.5),
                    }));
                }
            }

            if !query.state.trim().is_empty()
                && query.address.trim().is_empty()
                && query.city.trim().is_empty()
                && query.zip.trim().is_empty()
                && let Some(loc) = get_state_location(&query.state)
            {
                results.push(SearchResult::Location(loc));
            }

            if (!query.address.trim().is_empty() || !query.city.trim().is_empty())
                && download_tracker::begin_download().is_some()
            {
                let external_matches = geocoder(query);
                for m in external_matches {
                    results.push(SearchResult::Location(m));
                }
            }
        }
    }

    deduplicate_locations(&mut results);
    if !reference_points.is_empty() || !query.callsign.trim().is_empty() {
        let exact = (!query.callsign.trim().is_empty() && !query.callsign.contains('*'))
            .then_some(query.callsign.trim());
        rank_results_by_proximity(&mut results, reference_points, exact);
    }
    results.truncate(limit);

    Ok(results)
}

/// Collapses duplicate street-address hits (e.g. a cached address plus the matching
/// Census geocoder hit within 35 meters) so a single physical match can auto-jump.
fn deduplicate_locations(results: &mut Vec<SearchResult>) {
    let mut kept: Vec<SearchResult> = Vec::with_capacity(results.len());
    for candidate in results.drain(..) {
        let duplicate = match &candidate {
            SearchResult::Location(loc) => kept.iter().any(|existing| match existing {
                SearchResult::Location(other) => {
                    let dist = haversine_distance_m(loc.lat, loc.lon, other.lat, other.lon);
                    if dist > 35.0 {
                        return false;
                    }
                    let same_label = normalize_label(&loc.label) == normalize_label(&other.label);
                    let street_pair =
                        is_street_desc(&loc.description) && is_street_desc(&other.description);
                    same_label || street_pair
                }
                _ => false,
            }),
            _ => false,
        };
        if !duplicate {
            kept.push(candidate);
        }
    }
    *results = kept;
}

fn is_street_desc(desc: &str) -> bool {
    desc == "Cached Location" || desc == "Census Geocoder"
}

fn normalize_label(label: &str) -> String {
    label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}
