//! Viewport marker and bounding-box license queries.

use super::models::{HamBounds, HamFilter, HamLicense, HamMarker};
use super::schema::open_connection;
use anyhow::Result;
use rusqlite::params;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Visible-license count above which the map shows grid clusters instead of individual
/// locations.
pub(super) const HAM_CLUSTER_THRESHOLD: usize = 500;

pub(super) fn should_cluster_hams(visible_license_count: usize) -> bool {
    visible_license_count > HAM_CLUSTER_THRESHOLD
}

#[cfg(test)]
pub fn query_markers(
    database: &Path,
    bounds: HamBounds,
    zoom: f64,
    filter: &HamFilter,
    show_callsigns: bool,
) -> Result<Vec<HamMarker>> {
    query_markers_impl(database, bounds, zoom, filter, show_callsigns, None)
}

/// Runs a viewport query that SQLite will interrupt when a newer viewport
/// generation supersedes it.
///
/// Blocking: call from a worker. `generation` is the shared counter the UI bumps per viewport;
/// the query aborts once it no longer equals `expected_generation`.
pub fn query_markers_cancellable(
    database: &Path,
    bounds: HamBounds,
    zoom: f64,
    filter: &HamFilter,
    show_callsigns: bool,
    generation: Arc<AtomicU64>,
    expected_generation: u64,
) -> Result<Vec<HamMarker>> {
    query_markers_impl(
        database,
        bounds,
        zoom,
        filter,
        show_callsigns,
        Some((generation, expected_generation)),
    )
}

/// Returns up to 2,500 markers for the viewport, largest first. Above `HAM_CLUSTER_THRESHOLD`
/// licenses it groups them into screen-sized grid cells (cell size from `zoom`, floored so the
/// viewport holds at most 24x20 cells, or 10x9 with callsign labels); otherwise one marker per
/// distinct coordinate.
fn query_markers_impl(
    database: &Path,
    bounds: HamBounds,
    zoom: f64,
    filter: &HamFilter,
    show_callsigns: bool,
    cancellation: Option<(Arc<AtomicU64>, u64)>,
) -> Result<Vec<HamMarker>> {
    let conn = open_connection(database)?;
    if let Some((generation, expected_generation)) = cancellation {
        conn.progress_handler(
            1_000,
            Some(move || generation.load(Ordering::Acquire) != expected_generation),
        );
    }
    // Stop as soon as the viewport is known to be dense. This avoids a full
    // COUNT over a national view and keeps individual, scoreable locations
    // intact for the much more common sparse/local view.
    let visible_license_count = conn.query_row(
        "SELECT COUNT(*) FROM (
             SELECT 1
             FROM geocode_rtree r
             JOIN geocode g ON g.address_id = r.address_id
             JOIN license l ON l.address_id = g.address_id
             WHERE r.max_lon >= ?1 AND r.min_lon <= ?2
               AND r.max_lat >= ?3 AND r.min_lat <= ?4
               AND (
                    (?5 AND l.status = 'A') OR
                    (?6 AND l.status = 'E') OR
                    (?7 AND l.status = 'C') OR
                    (?8 AND l.status = 'T')
               )
               AND (
                    (?9 AND l.operator_class = 'T') OR
                    (?10 AND l.operator_class = 'G') OR
                    (?11 AND l.operator_class = 'E') OR
                    (?12 AND l.operator_class = 'A') OR
                    (?13 AND l.operator_class = 'N') OR
                    (?14 AND l.operator_class = 'P') OR
                    (?15 AND TRIM(l.operator_class) = '')
               )
               AND (
                    NOT ?16 OR
                    l.first_seen_date >= date('now', printf('-%d years', ?17))
               )
             LIMIT ?18
         )",
        params![
            bounds.west,
            bounds.east,
            bounds.south,
            bounds.north,
            filter.active,
            filter.expired,
            filter.canceled,
            filter.terminated,
            filter.technician,
            filter.general,
            filter.extra,
            filter.advanced,
            filter.novice,
            filter.technician_plus,
            filter.no_class,
            filter.recently_licensed_only,
            filter.recently_licensed_years,
            (HAM_CLUSTER_THRESHOLD + 1) as i64,
        ],
        |row| row.get::<_, usize>(0),
    )?;
    let cluster_view = should_cluster_hams(visible_license_count);
    let viewport_width = (bounds.east - bounds.west).abs().max(0.000_001);
    let viewport_height = (bounds.north - bounds.south).abs().max(0.000_001);
    // Keep clusters large enough to remain clickable and legible. Callsign
    // labels need substantially more horizontal room than marker-only mode.
    let target_cell_pixels = if show_callsigns { 96.0 } else { 44.0 };
    // Web-Mercator-style tile maths: 256 px tiles, 2^zoom tiles across the world. Latitude
    // spans 170 degrees rather than 180 so cells stay roughly as tall as they are wide.
    let zoom_cells = 2_f64.powf(zoom.clamp(1.0, 22.0)) * 256.0 / target_cell_pixels;
    let max_columns = if show_callsigns { 10.0 } else { 24.0 };
    let max_rows = if show_callsigns { 9.0 } else { 20.0 };
    let cell_lon = (360.0 / zoom_cells).max(viewport_width / max_columns);
    let cell_lat = (170.0 / zoom_cells).max(viewport_height / max_rows);
    let (grid_columns, coordinates, grouping) = if cluster_view {
        (
            "CAST((g.lon + 180.0) / ?1 AS INTEGER) AS gx,
             CAST((g.lat + 90.0) / ?2 AS INTEGER) AS gy",
            "AVG(g.lon), AVG(g.lat)",
            "gx, gy",
        )
    } else {
        ("0 AS gx, 0 AS gy", "g.lon, g.lat", "g.lon, g.lat")
    };

    let sql = format!(
        "SELECT
             {grid_columns},
             {coordinates},
             COUNT(*), COUNT(DISTINCT l.address_id),
             COUNT(DISTINCT printf('%.7f,%.7f', g.lat, g.lon)),
             MIN(l.uls_id), MIN(l.callsign), MIN(l.status),
             MIN(l.operator_class), MIN(l.grant_date), MIN(l.first_seen_date),
             MIN(l.expired_date),
             MIN(l.entity_name), MIN(a.street), MIN(a.city), MIN(a.state),
             MIN(a.zip), MIN(g.quality)
         FROM geocode_rtree r
         JOIN geocode g ON g.address_id = r.address_id
         JOIN address a ON a.address_id = g.address_id
         JOIN license l ON l.address_id = g.address_id
         WHERE r.max_lon >= ?3 AND r.min_lon <= ?4
           AND r.max_lat >= ?5 AND r.min_lat <= ?6
           AND (
                (?7 AND l.status = 'A') OR
                (?8 AND l.status = 'E') OR
                (?9 AND l.status = 'C') OR
                (?10 AND l.status = 'T')
           )
           AND (
                (?11 AND l.operator_class = 'T') OR
                (?12 AND l.operator_class = 'G') OR
                (?13 AND l.operator_class = 'E') OR
                (?14 AND l.operator_class = 'A') OR
                (?15 AND l.operator_class = 'N') OR
                (?16 AND l.operator_class = 'P') OR
                (?17 AND TRIM(l.operator_class) = '')
           )
           AND (
                NOT ?18 OR
                l.first_seen_date >= date('now', printf('-%d years', ?19))
           )
         GROUP BY {grouping}
         ORDER BY COUNT(*) DESC
         LIMIT 2500"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        params![
            cell_lon,
            cell_lat,
            bounds.west,
            bounds.east,
            bounds.south,
            bounds.north,
            filter.active,
            filter.expired,
            filter.canceled,
            filter.terminated,
            filter.technician,
            filter.general,
            filter.extra,
            filter.advanced,
            filter.novice,
            filter.technician_plus,
            filter.no_class,
            filter.recently_licensed_only,
            filter.recently_licensed_years,
        ],
        |row| {
            let gx: i64 = row.get(0)?;
            let gy: i64 = row.get(1)?;
            let license_count = row.get::<_, i64>(4)? as usize;
            let address_count = row.get::<_, i64>(5)? as usize;
            let location_count = row.get::<_, i64>(6)? as usize;
            let lon: f64 = row.get(2)?;
            let lat: f64 = row.get(3)?;
            let representative_callsign: String = row.get(8)?;
            let representative_operator_class: String = row.get(10)?;
            let single = if license_count == 1 {
                Some(HamLicense {
                    uls_id: row.get(7)?,
                    callsign: representative_callsign.clone(),
                    status: row.get(9)?,
                    operator_class: representative_operator_class.clone(),
                    grant_date: row.get(11)?,
                    first_seen_date: row.get(12)?,
                    expired_date: row.get(13)?,
                    entity_name: row.get(14)?,
                    street: row.get(15)?,
                    city: row.get(16)?,
                    state: row.get(17)?,
                    zip: row.get(18)?,
                    lat,
                    lon,
                    location_quality: row.get(19)?,
                })
            } else {
                None
            };
            let (west, south, east, north) = if cluster_view {
                (
                    gx as f64 * cell_lon - 180.0,
                    gy as f64 * cell_lat - 90.0,
                    (gx + 1) as f64 * cell_lon - 180.0,
                    (gy + 1) as f64 * cell_lat - 90.0,
                )
            } else {
                (lon, lat, lon, lat)
            };
            Ok(HamMarker {
                lat,
                lon,
                west,
                south,
                east,
                north,
                license_count,
                address_count,
                location_count,
                representative_callsign,
                representative_operator_class,
                single,
            })
        },
    )?;
    // A row error (including SQLite interrupting a superseded query) fails the whole call, so a
    // cancelled query is an `Err` rather than a plausible-looking short list. The viewport worker
    // treats an `Err` from a stale generation as a cancellation.
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Individual licenses in the box, ordered by callsign, at most `limit`. Blocking: call from
/// a worker.
pub fn query_licenses_in_bounds(
    database: &Path,
    bounds: HamBounds,
    filter: &HamFilter,
    limit: usize,
) -> Result<Vec<HamLicense>> {
    let conn = open_connection(database)?;
    let mut stmt = conn.prepare(
        "SELECT l.uls_id, l.callsign, l.status, l.operator_class,
                l.grant_date, l.first_seen_date, l.expired_date, l.entity_name,
                a.street, a.city, a.state, a.zip,
                g.lat, g.lon, g.quality
         FROM geocode_rtree r
         JOIN geocode g ON g.address_id = r.address_id
         JOIN address a ON a.address_id = g.address_id
         JOIN license l ON l.address_id = g.address_id
         WHERE r.max_lon >= ?1 AND r.min_lon <= ?2
           AND r.max_lat >= ?3 AND r.min_lat <= ?4
           AND ((?5 AND l.status='A') OR (?6 AND l.status='E')
                OR (?7 AND l.status='C') OR (?8 AND l.status='T'))
           AND ((?9 AND l.operator_class='T') OR (?10 AND l.operator_class='G')
                OR (?11 AND l.operator_class='E') OR (?12 AND l.operator_class='A')
                OR (?13 AND l.operator_class='N') OR (?14 AND l.operator_class='P')
                OR (?15 AND TRIM(l.operator_class)=''))
           AND (NOT ?16 OR l.first_seen_date >= date('now', printf('-%d years', ?17)))
         ORDER BY l.callsign COLLATE NOCASE
         LIMIT ?18",
    )?;
    let rows = stmt.query_map(
        params![
            bounds.west,
            bounds.east,
            bounds.south,
            bounds.north,
            filter.active,
            filter.expired,
            filter.canceled,
            filter.terminated,
            filter.technician,
            filter.general,
            filter.extra,
            filter.advanced,
            filter.novice,
            filter.technician_plus,
            filter.no_class,
            filter.recently_licensed_only,
            filter.recently_licensed_years,
            limit as i64,
        ],
        |row| {
            Ok(HamLicense {
                uls_id: row.get(0)?,
                callsign: row.get(1)?,
                status: row.get(2)?,
                operator_class: row.get(3)?,
                grant_date: row.get(4)?,
                first_seen_date: row.get(5)?,
                expired_date: row.get(6)?,
                entity_name: row.get(7)?,
                street: row.get(8)?,
                city: row.get(9)?,
                state: row.get(10)?,
                zip: row.get(11)?,
                lat: row.get(12)?,
                lon: row.get(13)?,
                location_quality: row.get(14)?,
            })
        },
    )?;
    Ok(rows.filter_map(std::result::Result::ok).collect())
}
