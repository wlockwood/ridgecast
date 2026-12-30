//! Batch geocoding of licenses near the viewport and ZIP centroid backfill.

use super::CENSUS_ZCTA_URL;
use super::import::MAX_ARCHIVE_TEXT_BYTES;
use super::models::{HamBounds, HamCallsignMatch, HamCatalogMetadata, HamFilter};
use super::schema::{load_metadata, open_connection, set_metadata_tx, unix_now};
use crate::engine::download_tracker;
use crate::engine::download_tracker::DownloadTicket;
use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::Mutex;

// Find and the overlay can look up the same address concurrently. Recheck the
// cache under this lock before posting, and hold it until the results are stored.
static CENSUS_BATCH: Mutex<()> = Mutex::new(());

/// Resolves a small set of search hits via the shared address cache and Census batch service.
/// Runs on a worker. The address is checked again in case the catalog changed after the search.
pub fn geocode_search_matches(
    database: &Path,
    matches: &mut [HamCallsignMatch],
    generation: u64,
) -> Result<()> {
    geocode_search_matches_with(database, matches, |batch| {
        let ticket = download_tracker::begin_download_for_generation(generation)
            .ok_or_else(|| anyhow!("Census geocoding is offline or canceled"))?;
        let client = reqwest::blocking::Client::builder()
            .user_agent("RidgeCast/0.1 Census batch geocoder")
            .timeout(std::time::Duration::from_secs(15))
            .build()?;
        submit_census_batch(database, &client, ticket, batch)
    })
}

fn geocode_search_matches_with(
    database: &Path,
    matches: &mut [HamCallsignMatch],
    submit: impl FnOnce(&[CensusAddress]) -> Result<()>,
) -> Result<()> {
    let conn = open_connection(database)?;
    let mut address_for_match = conn.prepare(
        "SELECT a.address_id, g.lat, g.lon, COALESCE(g.quality, ''),
                g.address_id IS NULL OR g.status = 'error'
         FROM license l
         JOIN address a ON a.address_id = l.address_id
         LEFT JOIN geocode g ON g.address_id = a.address_id
         WHERE l.uls_id = ?1 AND a.street = ?2 AND a.city = ?3 AND a.state = ?4 AND a.zip = ?5
           AND LENGTH(TRIM(a.street)) > 0 AND LENGTH(TRIM(a.state)) = 2",
    )?;
    let mut batch: Vec<CensusAddress> = Vec::new();
    let mut pending = Vec::new();
    for hit in matches {
        let row = address_for_match
            .query_row(
                params![hit.uls_id, hit.street, hit.city, hit.state, hit.zip],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<f64>>(1)?,
                        row.get::<_, Option<f64>>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, bool>(4)?,
                    ))
                },
            )
            .optional()?;
        if let Some((id, lat, lon, quality, needs_request)) = row {
            if lat.is_some() && lon.is_some() {
                (hit.lat, hit.lon, hit.location_quality) = (lat, lon, quality);
            } else if needs_request {
                if !batch.iter().any(|address| address.0 == id) {
                    batch.push((
                        id,
                        hit.street.clone(),
                        hit.city.clone(),
                        hit.state.clone(),
                        hit.zip.clone(),
                    ));
                }
                pending.push((id, hit));
            }
        }
    }
    if batch.is_empty() {
        return Ok(());
    }

    submit(&batch)?;

    let mut geocode =
        conn.prepare("SELECT lat, lon, quality FROM geocode WHERE address_id = ?1")?;
    for (id, hit) in pending {
        (hit.lat, hit.lon, hit.location_quality) =
            geocode.query_row([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    }
    Ok(())
}

/// Geocodes, through the Census batch service, addresses near `bounds` that have no stored
/// result and match `filter`. Blocking and network-bound (batches of up to 10,000 addresses,
/// five-minute timeout each): run on a worker thread.
///
/// The area is widened by `margin_km` (capped at 500) and refused if the view is wider than
/// 20 degrees or taller than 15, to keep a national view from queueing millions of addresses.
/// Results are written per batch, so an interruption keeps what finished. `progress` gets
/// (done, total, stage).
pub fn geocode_missing_nearby(
    database: &Path,
    bounds: HamBounds,
    margin_km: f64,
    filter: &HamFilter,
    mut progress: impl FnMut(usize, usize, &str),
) -> Result<HamCatalogMetadata> {
    let geocoder = NearbyGeocoder::new(database, bounds, &mut progress)?;
    let search_bounds = expand_bounds_km(bounds, margin_km.clamp(0.0, 500.0));
    geocode_area(
        database,
        search_bounds,
        filter,
        geocoder.started,
        progress,
        |batch| geocoder.submit(batch),
    )
}

pub fn geocode_view_supported(bounds: HamBounds) -> bool {
    let width = bounds.east - bounds.west;
    let height = bounds.north - bounds.south;
    width > 0.0
        && width <= 20.0
        && height > 0.0
        && height <= 15.0
        && bounds.south > -90.0
        && bounds.north < 90.0
}

fn expand_bounds(bounds: HamBounds, lon_margin: f64, lat_margin: f64) -> HamBounds {
    HamBounds {
        west: (bounds.west - lon_margin).max(-180.0),
        south: (bounds.south - lat_margin).max(-90.0),
        east: (bounds.east + lon_margin).min(180.0),
        north: (bounds.north + lat_margin).min(90.0),
    }
}

fn expand_bounds_km(bounds: HamBounds, margin_km: f64) -> HamBounds {
    let center_lat = (bounds.north + bounds.south) * 0.5;
    let lat_margin = margin_km / 111.0;
    let lon_margin = lat_margin / center_lat.to_radians().cos().abs().max(0.15);
    expand_bounds(bounds, lon_margin, lat_margin)
}

/// Resolve the visible viewport, publish its metadata, then warm the cache one
/// viewport beyond each edge, including the corners. Both passes share their
/// retry cutoff so an incomplete response is never retried during prefetch.
pub fn geocode_view_and_neighbors(
    database: &Path,
    bounds: HamBounds,
    filter: &HamFilter,
    mut progress: impl FnMut(usize, usize, &str),
    view_resolved: impl FnOnce(HamCatalogMetadata),
) -> Result<HamCatalogMetadata> {
    let geocoder = NearbyGeocoder::new(database, bounds, &mut progress)?;
    resolve_view_areas(bounds, view_resolved, |area, prefetch| {
        if !download_tracker::checkpoint(geocoder.ticket) {
            return Err(anyhow!("Census geocoding canceled"));
        }
        geocode_area(
            database,
            area,
            filter,
            geocoder.started,
            |done, total, stage| {
                let message = if prefetch {
                    "Prefetching amateur licenses around the map"
                } else {
                    stage
                };
                progress(done, total, message);
            },
            |batch| geocoder.submit(batch),
        )
    })
}

fn resolve_view_areas(
    bounds: HamBounds,
    view_resolved: impl FnOnce(HamCatalogMetadata),
    mut resolve: impl FnMut(HamBounds, bool) -> Result<HamCatalogMetadata>,
) -> Result<HamCatalogMetadata> {
    view_resolved(resolve(bounds, false)?);
    // The map uses Web Mercator. A screen's latitude span shrinks toward the
    // poles, so extend the vertical edges in projected coordinates.
    let south = bounds.south.to_radians().tan().asinh();
    let north = bounds.north.to_radians().tan().asinh();
    let height = north - south;
    let neighbors = HamBounds {
        south: (south - height).sinh().atan().to_degrees(),
        north: (north + height).sinh().atan().to_degrees(),
        ..expand_bounds(bounds, bounds.east - bounds.west, 0.0)
    };
    resolve(neighbors, true)
}

struct NearbyGeocoder<'a> {
    database: &'a Path,
    ticket: DownloadTicket,
    client: reqwest::blocking::Client,
    started: i64,
}

impl<'a> NearbyGeocoder<'a> {
    fn new(
        database: &'a Path,
        bounds: HamBounds,
        progress: &mut impl FnMut(usize, usize, &str),
    ) -> Result<Self> {
        if !geocode_view_supported(bounds) {
            return Err(anyhow!(
                "zoom in before finding nearby hams; the current view is too large"
            ));
        }
        let ticket = download_tracker::begin_download()
            .ok_or_else(|| anyhow!("downloads are offline or canceled"))?;
        ensure_zip_centroids(database, ticket, progress)?;
        let client = reqwest::blocking::Client::builder()
            .user_agent("RidgeCast/0.1 Census batch geocoder")
            .timeout(std::time::Duration::from_secs(300))
            .build()?;
        Ok(Self {
            database,
            ticket,
            client,
            started: unix_now(),
        })
    }

    fn submit(&self, batch: &[CensusAddress]) -> Result<()> {
        submit_census_batch(self.database, &self.client, self.ticket, batch)
    }
}

fn geocode_area(
    database: &Path,
    search_bounds: HamBounds,
    filter: &HamFilter,
    run_started_unix: i64,
    mut progress: impl FnMut(usize, usize, &str),
    mut submit: impl FnMut(&[CensusAddress]) -> Result<()>,
) -> Result<HamCatalogMetadata> {
    let mut scope_conn = open_connection(database)?;
    prepare_nearby_zip_scope(&mut scope_conn, search_bounds)?;
    let filter_params = [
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
    ];
    // Addresses a previous run recorded as `error` (a dropped or failed response) are tried again;
    // errors recorded during this run are not, or a persistent failure would loop forever.
    let total = {
        scope_conn.query_row(
            "SELECT COUNT(DISTINCT a.address_id)
             FROM address a
             JOIN license l ON l.address_id = a.address_id
             LEFT JOIN geocode g ON g.address_id = a.address_id
             WHERE (g.address_id IS NULL
                    OR (g.status = 'error' AND g.attempted_at_unix < ?14))
               AND LENGTH(TRIM(a.street)) > 0
               AND LENGTH(TRIM(a.state)) = 2
               AND address_is_nearby(a.zip)
               AND ((?1 AND l.status='A') OR (?2 AND l.status='E')
                    OR (?3 AND l.status='C') OR (?4 AND l.status='T'))
               AND ((?5 AND l.operator_class='T') OR (?6 AND l.operator_class='G')
                    OR (?7 AND l.operator_class='E') OR (?8 AND l.operator_class='A')
                    OR (?9 AND l.operator_class='N') OR (?10 AND l.operator_class='P')
                    OR (?11 AND TRIM(l.operator_class)=''))
               AND (NOT ?12 OR l.first_seen_date >= date('now', printf('-%d years', ?13)))",
            params![
                filter_params[0],
                filter_params[1],
                filter_params[2],
                filter_params[3],
                filter_params[4],
                filter_params[5],
                filter_params[6],
                filter_params[7],
                filter_params[8],
                filter_params[9],
                filter_params[10],
                filter_params[11],
                filter.recently_licensed_years,
                run_started_unix,
            ],
            |row| row.get::<_, i64>(0),
        )? as usize
    };
    let mut completed = 0usize;
    progress(completed, total, "Preparing nearby Census batches");

    while completed < total {
        if !download_tracker::current_task_active() {
            return Err(anyhow!("Census geocoding canceled"));
        }
        let batch = {
            let mut stmt = scope_conn.prepare(
                "SELECT DISTINCT a.address_id, a.street, a.city, a.state, a.zip
                 FROM address a
                 JOIN license l ON l.address_id = a.address_id
                 LEFT JOIN geocode g ON g.address_id = a.address_id
                 WHERE (g.address_id IS NULL
                        OR (g.status = 'error' AND g.attempted_at_unix < ?14))
                   AND LENGTH(TRIM(a.street)) > 0
                   AND LENGTH(TRIM(a.state)) = 2
                   AND address_is_nearby(a.zip)
                   AND ((?1 AND l.status='A') OR (?2 AND l.status='E')
                        OR (?3 AND l.status='C') OR (?4 AND l.status='T'))
                   AND ((?5 AND l.operator_class='T') OR (?6 AND l.operator_class='G')
                        OR (?7 AND l.operator_class='E') OR (?8 AND l.operator_class='A')
                        OR (?9 AND l.operator_class='N') OR (?10 AND l.operator_class='P')
                        OR (?11 AND TRIM(l.operator_class)=''))
                   AND (NOT ?12 OR l.first_seen_date >= date('now', printf('-%d years', ?13)))
                 ORDER BY a.address_id
                 LIMIT 10000",
            )?;
            let rows = stmt.query_map(
                params![
                    filter_params[0],
                    filter_params[1],
                    filter_params[2],
                    filter_params[3],
                    filter_params[4],
                    filter_params[5],
                    filter_params[6],
                    filter_params[7],
                    filter_params[8],
                    filter_params[9],
                    filter_params[10],
                    filter_params[11],
                    filter.recently_licensed_years,
                    run_started_unix,
                ],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )?;
            rows.filter_map(std::result::Result::ok).collect::<Vec<_>>()
        };
        if batch.is_empty() {
            break;
        }

        progress(completed, total, "Submitting Census batch");
        submit(&batch)?;
        completed += batch.len();
        progress(completed, total, "Census geocoding");
    }

    fill_zip_centroids(database)?;
    progress(total, total, "Geocoding complete");
    load_metadata(database)
}

type CensusAddress = (i64, String, String, String, String);

fn submit_census_batch(
    database: &Path,
    client: &reqwest::blocking::Client,
    ticket: DownloadTicket,
    batch: &[CensusAddress],
) -> Result<()> {
    let _batch = CENSUS_BATCH
        .lock()
        .map_err(|_| anyhow!("Census batch lock poisoned"))?;
    let batch = {
        let conn = open_connection(database)?;
        let mut cached = conn.prepare(
            "SELECT EXISTS(SELECT 1 FROM geocode WHERE address_id = ?1 AND status <> 'error')",
        )?;
        let mut pending = Vec::with_capacity(batch.len());
        for address in batch {
            if !cached.query_row([address.0], |row| row.get::<_, bool>(0))? {
                pending.push(address.clone());
            }
        }
        pending
    };
    if batch.is_empty() {
        return Ok(());
    }
    let mut writer = csv::WriterBuilder::new()
        .has_headers(false)
        .from_writer(Vec::new());
    for (id, street, city, state, zip) in &batch {
        writer.write_record([id.to_string().as_str(), street, city, state, zip])?;
    }
    let form = reqwest::blocking::multipart::Form::new()
        .text("benchmark", "Public_AR_Current")
        .part(
            "addressFile",
            reqwest::blocking::multipart::Part::bytes(writer.into_inner()?)
                .file_name("ridgecast-addresses.csv")
                .mime_str("text/csv")?,
        );
    if !download_tracker::checkpoint(ticket) {
        return Err(anyhow!("Census geocoding canceled"));
    }
    let body = client
        .post("https://geocoding.geo.census.gov/geocoder/locations/addressbatch")
        .multipart(form)
        .send()
        .context("submitting Census geocoder batch")?
        .error_for_status()
        .context("Census geocoder rejected the batch")?
        .bytes()?;
    apply_census_results(database, &batch, &body)
}

/// Registers a connection-local SQL function `address_is_nearby(zip)` for the geocode queries.
///
/// Prefer centroids inside `bounds` and fall back to the nearest local centroid for tight views.
/// Include shared three-digit prefixes so postal-only ZIPs also get geocoded.
pub(super) fn prepare_nearby_zip_scope(conn: &mut Connection, bounds: HamBounds) -> Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS temp.nearby_zip;
         DROP TABLE IF EXISTS temp.nearby_zip_prefix;
         CREATE TEMP TABLE nearby_zip(zip TEXT PRIMARY KEY) WITHOUT ROWID;
         CREATE TEMP TABLE nearby_zip_prefix(prefix TEXT PRIMARY KEY) WITHOUT ROWID;",
    )?;
    let selected = conn.execute(
        "INSERT INTO nearby_zip(zip)
         SELECT z.zip
         FROM zip_centroid_rtree r
         JOIN zip_centroid z ON z.zip_id = r.zip_id
         WHERE r.max_lon >= ?1 AND r.min_lon <= ?2
           AND r.max_lat >= ?3 AND r.min_lat <= ?4",
        params![bounds.west, bounds.east, bounds.south, bounds.north],
    )?;
    if selected == 0 {
        // At street zoom a view can be wholly inside a ZIP area without its centroid.
        let expanded = expand_bounds_km(bounds, 40.0);
        let lon = (bounds.west + bounds.east) * 0.5;
        let lat = (bounds.south + bounds.north) * 0.5;
        let lon_scale = lat.to_radians().cos().abs();
        conn.execute(
            "INSERT INTO nearby_zip(zip)
             SELECT z.zip
             FROM zip_centroid_rtree r
             JOIN zip_centroid z ON z.zip_id = r.zip_id
             WHERE r.max_lon >= ?1 AND r.min_lon <= ?2
               AND r.max_lat >= ?3 AND r.min_lat <= ?4
             ORDER BY ((z.lon - ?5) * ?7) * ((z.lon - ?5) * ?7)
                        + (z.lat - ?6) * (z.lat - ?6), z.zip
             LIMIT 1",
            params![
                expanded.west,
                expanded.east,
                expanded.south,
                expanded.north,
                lon,
                lat,
                lon_scale
            ],
        )?;
    }
    conn.execute(
        "INSERT OR IGNORE INTO nearby_zip_prefix(prefix)
         SELECT DISTINCT SUBSTR(zip, 1, 3) FROM nearby_zip",
        [],
    )?;
    conn.create_scalar_function(
        "address_is_nearby",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        {
            let nearby_zips: std::collections::HashSet<String> = {
                let mut stmt = conn.prepare("SELECT zip FROM nearby_zip")?;
                stmt.query_map([], |row| row.get(0))?
                    .filter_map(std::result::Result::ok)
                    .collect()
            };
            let nearby_prefixes: std::collections::HashSet<String> = nearby_zips
                .iter()
                .filter_map(|zip| zip.get(..3).map(str::to_string))
                .collect();
            move |context| {
                let value = context.get::<String>(0)?;
                let zip = value.trim().chars().take(5).collect::<String>();
                Ok(nearby_zips.contains(&zip)
                    || zip
                        .get(..3)
                        .is_some_and(|prefix| nearby_prefixes.contains(prefix)))
            }
        },
    )?;
    Ok(())
}

/// Loads the Census ZCTA gazetteer into `zip_centroid` once; a no-op if it is already there.
/// Blocking download (small, size-capped) when the table is empty.
fn ensure_zip_centroids(
    database: &Path,
    ticket: DownloadTicket,
    progress: &mut impl FnMut(usize, usize, &str),
) -> Result<()> {
    let existing = {
        let conn = open_connection(database)?;
        conn.query_row("SELECT COUNT(*) FROM zip_centroid", [], |row| {
            row.get::<_, i64>(0)
        })?
    };
    if existing > 0 {
        return Ok(());
    }

    progress(0, 1, "Downloading Census postal-area index");
    let client = reqwest::blocking::Client::builder()
        .user_agent("RidgeCast/0.1 Census ZCTA index")
        .timeout(std::time::Duration::from_secs(120))
        .build()?;
    // Buffered whole because `ZipArchive` seeks, so the transfer is capped
    // instead. The published gazetteer is a few megabytes; the ceiling is here
    // so a redirected or replaced response cannot decide how much memory this
    // import takes.
    if !download_tracker::checkpoint(ticket) {
        return Err(anyhow!("Census postal-area download canceled"));
    }
    let mut response = client
        .get(CENSUS_ZCTA_URL)
        .send()
        .context("downloading Census postal-area index")?
        .error_for_status()
        .context("Census postal-area index download failed")?;
    let mut bytes = Vec::new();
    response
        .by_ref()
        .take(MAX_ARCHIVE_TEXT_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("reading Census postal-area index")?;
    if bytes.len() as u64 > MAX_ARCHIVE_TEXT_BYTES {
        return Err(anyhow!("the Census postal-area index is implausibly large"));
    }
    let mut archive =
        crate::archive::open(std::io::Cursor::new(bytes), MAX_ARCHIVE_TEXT_BYTES, 256)
            .context("reading Census postal-area index")?;
    let entry_index = (0..archive.len())
        .find(|index| {
            archive
                .by_index(*index)
                .map(|entry| entry.name().ends_with("_Gaz_zcta_national.txt"))
                .unwrap_or(false)
        })
        .ok_or_else(|| anyhow!("Census postal-area index did not contain a ZCTA table"))?;
    let mut text = String::new();
    archive
        .by_index(entry_index)?
        .take(MAX_ARCHIVE_TEXT_BYTES + 1)
        .read_to_string(&mut text)
        .context("reading Census ZCTA table")?;
    if text.len() as u64 > MAX_ARCHIVE_TEXT_BYTES {
        return Err(anyhow!("the Census postal-area index is implausibly large"));
    }
    let mut lines = text.lines();
    let header = lines
        .next()
        .ok_or_else(|| anyhow!("Census ZCTA table was empty"))?
        .split('|')
        .map(str::trim)
        .collect::<Vec<_>>();
    let column = |name: &str| {
        header
            .iter()
            .position(|candidate| candidate.eq_ignore_ascii_case(name))
            .ok_or_else(|| anyhow!("Census ZCTA table is missing {name}"))
    };
    let zip_column = column("GEOID")?;
    let lat_column = column("INTPTLAT")?;
    let lon_column = column("INTPTLONG")?;

    let mut conn = open_connection(database)?;
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM zip_centroid_rtree", [])?;
    tx.execute("DELETE FROM zip_centroid", [])?;
    {
        let mut insert =
            tx.prepare_cached("INSERT INTO zip_centroid(zip, lat, lon) VALUES (?1, ?2, ?3)")?;
        let mut insert_rtree = tx.prepare_cached(
            "INSERT INTO zip_centroid_rtree
             (zip_id, min_lon, max_lon, min_lat, max_lat)
             VALUES (?1, ?2, ?2, ?3, ?3)",
        )?;
        for line in lines {
            let fields = line.split('|').map(str::trim).collect::<Vec<_>>();
            let Some(zip) = fields.get(zip_column).filter(|value| value.len() == 5) else {
                continue;
            };
            let (Some(lat), Some(lon)) = (
                fields
                    .get(lat_column)
                    .and_then(|value| value.parse::<f64>().ok()),
                fields
                    .get(lon_column)
                    .and_then(|value| value.parse::<f64>().ok()),
            ) else {
                continue;
            };
            insert.execute(params![zip, lat, lon])?;
            let id = tx.last_insert_rowid();
            insert_rtree.execute(params![id, lon, lat])?;
        }
    }
    set_metadata_tx(&tx, "zip_centroid_source", CENSUS_ZCTA_URL)?;
    tx.commit()?;
    progress(1, 1, "Census postal-area index ready");
    Ok(())
}

/// Stores one Census batch response. Every address in `batch` gets a geocode row: addresses
/// the service dropped are recorded with status `error`, which stops the batch loop from
/// requesting them forever within one run; a later run retries them. The response columns are: id, input, match status, quality,
/// matched address, "lon,lat" (longitude first).
fn apply_census_results(database: &Path, batch: &[CensusAddress], body: &[u8]) -> Result<()> {
    type CensusMatch = (String, Option<f64>, Option<f64>, String, String);

    let mut parsed = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(body);
    let mut results: HashMap<i64, CensusMatch> = HashMap::new();
    for record in parsed.records() {
        let record = record?;
        let Some(id) = record
            .get(0)
            .and_then(|value| value.trim().parse::<i64>().ok())
        else {
            continue;
        };
        let match_status = record.get(2).unwrap_or("No_Match").trim();
        let quality = record.get(3).unwrap_or("").trim().to_string();
        let matched = record.get(4).unwrap_or("").trim().to_string();
        let coords = record.get(5).unwrap_or("");
        let mut parts = coords.split(',').map(str::trim);
        let lon = parts
            .next()
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|lon| (-180.0..=180.0).contains(lon));
        let lat = parts
            .next()
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|lat| (-90.0..=90.0).contains(lat));
        let status = if match_status.eq_ignore_ascii_case("Match") {
            "match"
        } else if match_status.eq_ignore_ascii_case("Tie") {
            "tie"
        } else {
            "no_match"
        };
        let (lat, lon) = lat
            .zip(lon)
            .filter(|_| status == "match")
            .map_or((None, None), |(lat, lon)| (Some(lat), Some(lon)));
        results.insert(id, (status.to_string(), lat, lon, quality, matched));
    }

    let mut conn = open_connection(database)?;
    let tx = conn.transaction()?;
    {
        let mut insert = tx.prepare_cached(
            "INSERT INTO geocode
             (address_id, provider, provider_version, status, lat, lon, quality,
              matched_address, attempted_at_unix)
             VALUES (?1, 'census', 'Public_AR_Current', ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(address_id) DO UPDATE SET
                provider=excluded.provider,
                provider_version=excluded.provider_version,
                status=excluded.status,
                lat=excluded.lat,
                lon=excluded.lon,
                quality=excluded.quality,
                matched_address=excluded.matched_address,
                attempted_at_unix=excluded.attempted_at_unix
             WHERE excluded.lat IS NOT NULL OR geocode.lat IS NULL OR geocode.lon IS NULL",
        )?;
        let mut rtree = tx.prepare_cached(
            "INSERT OR REPLACE INTO geocode_rtree
             (address_id, min_lon, max_lon, min_lat, max_lat)
             VALUES (?1, ?2, ?2, ?3, ?3)",
        )?;
        let now = unix_now();
        for (id, ..) in batch {
            let (status, lat, lon, quality, matched) = results.remove(id).unwrap_or_else(|| {
                (
                    "error".to_string(),
                    None,
                    None,
                    "missing_response".to_string(),
                    String::new(),
                )
            });
            if insert.execute(params![id, status, lat, lon, quality, matched, now])? > 0
                && let (Some(lat), Some(lon)) = (lat, lon)
            {
                rtree.execute(params![id, lon, lat])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

/// Give PO boxes and other unmatched addresses an explicitly low-accuracy
/// location using the Census ZCTA index. Postal-only ZIPs use their ZIP-prefix
/// region, which keeps them local without pretending to be an address match.
fn fill_zip_centroids(database: &Path) -> Result<()> {
    let mut conn = open_connection(database)?;
    let centroids: HashMap<String, (f64, f64)> = {
        let mut stmt = conn.prepare("SELECT zip, lat, lon FROM zip_centroid")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                (row.get::<_, f64>(1)?, row.get::<_, f64>(2)?),
            ))
        })?;
        rows.filter_map(std::result::Result::ok).collect()
    };
    let prefix_centroids: HashMap<String, (f64, f64)> = {
        let mut stmt = conn.prepare(
            "SELECT SUBSTR(zip, 1, 3), AVG(lat), AVG(lon)
             FROM zip_centroid
             GROUP BY SUBSTR(zip, 1, 3)",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                (row.get::<_, f64>(1)?, row.get::<_, f64>(2)?),
            ))
        })?;
        rows.filter_map(std::result::Result::ok).collect()
    };
    let unmatched = {
        let mut stmt = conn.prepare(
            "SELECT g.address_id, SUBSTR(a.zip, 1, 5)
             FROM geocode g
             JOIN address a ON a.address_id = g.address_id
             WHERE g.lat IS NULL AND g.lon IS NULL
               AND g.status IN ('no_match', 'tie')",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.filter_map(std::result::Result::ok).collect::<Vec<_>>()
    };

    let tx = conn.transaction()?;
    {
        let mut update = tx.prepare_cached(
            "UPDATE geocode
             SET provider='derived-zcta', lat=?2, lon=?3, quality=?4
             WHERE address_id=?1",
        )?;
        let mut rtree = tx.prepare_cached(
            "INSERT OR REPLACE INTO geocode_rtree
             (address_id, min_lon, max_lon, min_lat, max_lat)
             VALUES (?1, ?2, ?2, ?3, ?3)",
        )?;
        for (id, zip) in unmatched {
            let location = centroids
                .get(&zip)
                .copied()
                .map(|point| (point, "ZIP-area centroid (not an address match)"))
                .or_else(|| {
                    zip.get(..3)
                        .and_then(|prefix| prefix_centroids.get(prefix))
                        .copied()
                        .map(|point| (point, "ZIP-prefix centroid (not an address match)"))
                });
            if let Some(((lat, lon), quality)) = location {
                update.execute(params![id, lat, lon, quality])?;
                rtree.execute(params![id, lon, lat])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amateur::{AdvancedSearchQuery, SearchResult, initialize_database, search_advanced};
    use std::cell::Cell;

    #[test]
    fn viewport_resolves_before_prefetch_and_reuses_cached_outcomes() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("amateur.sqlite");
        initialize_database(&database).unwrap();
        let conn = open_connection(&database).unwrap();
        for (id, zip, lat, lon) in [
            (1, "98101", 47.5, -122.5), // Visible view
            (2, "98201", 48.5, -122.5), // North
            (3, "98301", 46.5, -122.5), // South
            (4, "98401", 47.5, -123.5), // West
            (5, "98501", 47.5, -121.5), // East
            (6, "98601", 48.5, -121.5), // Northeast corner
            (7, "98701", 49.5, -122.5), // Outside prefetch area
        ] {
            conn.execute(
                "INSERT INTO zip_centroid VALUES (?1, ?2, ?3, ?4)",
                params![id, zip, lat, lon],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO zip_centroid_rtree VALUES (?1, ?2, ?2, ?3, ?3)",
                params![id, lon, lat],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO address VALUES (?1, ?2, '10 Main St', 'Test', 'WA', ?2)",
                params![id, zip],
            )
            .unwrap();
            conn.execute("INSERT INTO license (uls_id, callsign, status, radio_service, address_id) VALUES (?1, 'K1TEST', 'A', 'HA', ?1)", [id]).unwrap();
        }
        drop(conn);

        let view = HamBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        };
        let visible_resolved = Cell::new(false);
        let filter = HamFilter::default();
        let started = unix_now();
        let metadata = resolve_view_areas(
            view,
            |visible| {
                assert_eq!(visible.geocoded_address_count, 1);
                visible_resolved.set(true);
            },
            |bounds, prefetch| {
                assert_eq!(prefetch, visible_resolved.get());
                geocode_area(
                    &database,
                    bounds,
                    &filter,
                    started,
                    |_, _, _| {},
                    |batch| {
                        let ids = batch.iter().map(|address| address.0).collect::<Vec<_>>();
                        if prefetch {
                            assert_eq!(ids, [2, 3, 4, 5, 6]);
                        } else {
                            assert_eq!(ids, [1]);
                        }
                        let mut body = Vec::new();
                        for id in ids {
                            use std::io::Write;
                            if id == 2 {
                                writeln!(body, "{id},10 Main St,No_Match,,").unwrap();
                            } else {
                                writeln!(
                                    body,
                                    "{id},10 Main St,Match,Exact,10 Main St,\"-122.5,47.5\""
                                )
                                .unwrap();
                            }
                        }
                        apply_census_results(&database, batch, &body)
                    },
                )
            },
        )
        .unwrap();
        assert_eq!(metadata.geocoded_address_count, 6);

        let north_view = HamBounds {
            south: 48.0,
            north: 49.0,
            ..view
        };
        resolve_view_areas(
            view,
            |_| {},
            |area, _| {
                geocode_area(
                    &database,
                    area,
                    &filter,
                    unix_now(),
                    |_, _, _| {},
                    |_| panic!("returning to a cached viewport must not submit another batch"),
                )
            },
        )
        .unwrap();
        geocode_area(
            &database,
            north_view,
            &filter,
            unix_now(),
            |_, _, _| {},
            |_| panic!("panning into a prefetched viewport must use its cached addresses"),
        )
        .unwrap();
    }

    #[test]
    fn search_geocoding_shares_one_address_request_and_reuses_the_cached_location() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("amateur.sqlite");
        initialize_database(&database).unwrap();
        let conn = open_connection(&database).unwrap();
        conn.execute_batch(
            "INSERT INTO address (address_id, normalized, street, city, state, zip)
             VALUES (1, 'test', '10 Main St', 'Seattle', 'WA', '98101');
             INSERT INTO license (uls_id, callsign, status, radio_service, address_id)
             VALUES (1, 'K1TEST', 'A', 'HA', 1), (2, 'K1TESTA', 'A', 'HA', 1);",
        )
        .unwrap();
        let mut hits: Vec<_> = search_advanced(
            &database,
            &AdvancedSearchQuery {
                callsign: "K1TEST".into(),
                ..Default::default()
            },
            5,
        )
        .unwrap()
        .into_iter()
        .filter_map(|result| match result {
            SearchResult::Ham(hit) => Some(hit),
            _ => None,
        })
        .collect();
        assert_eq!(hits.len(), 2);

        let mut cached = hits.clone();
        geocode_search_matches_with(&database, &mut hits, |batch| {
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0].0, 1);
            apply_census_results(
                &database,
                batch,
                b"1,10 Main St,Match,Exact,10 Main St,\"-122.33,47.61\"\n",
            )
        })
        .unwrap();
        geocode_search_matches_with(&database, &mut cached, |_| {
            panic!("the address should already be cached")
        })
        .unwrap();
        assert!(hits.iter().chain(&cached).all(|hit| {
            (hit.lat, hit.lon) == (Some(47.61), Some(-122.33)) && hit.location_quality == "Exact"
        }));
        let indexed: i64 = conn
            .query_row("SELECT COUNT(*) FROM geocode_rtree", [], |row| row.get(0))
            .unwrap();
        assert_eq!(indexed, 1);
    }
}
