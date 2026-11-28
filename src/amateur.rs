//! Local FCC Universal Licensing System (ULS) amateur-license catalog.
//!
//! FCC records remain a map/search overlay until the user explicitly turns one
//! into a planning node.  The catalog is backed by SQLite so the full national
//! data set never needs to be resident in application memory.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use directories::ProjectDirs;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::engine::download_tracker::{self, DownloadTicket};

pub const FCC_AMATEUR_URL: &str = "https://data.fcc.gov/download/pub/uls/complete/l_amat.zip";
pub const CENSUS_ZCTA_URL: &str = "https://www2.census.gov/geo/docs/maps-data/data/gazetteer/2025_Gazetteer/2025_Gaz_zcta_national.zip";
/// Visible-license count above which the map shows grid clusters instead of individual
/// locations.
const HAM_CLUSTER_THRESHOLD: usize = 500;

fn should_cluster_hams(visible_license_count: usize) -> bool {
    visible_license_count > HAM_CLUSTER_THRESHOLD
}

/// Which licenses the map and queries include. A license is shown when its status flag and
/// its operator-class flag are both on (and, if requested, it is recent). The class flags map
/// to the FCC codes T, G, E, A, N and P; `no_class` covers a blank class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HamFilter {
    pub active: bool,
    pub expired: bool,
    pub canceled: bool,
    pub terminated: bool,
    pub technician: bool,
    pub general: bool,
    pub extra: bool,
    pub advanced: bool,
    pub novice: bool,
    pub technician_plus: bool,
    pub no_class: bool,
    /// Keep only licenses whose first-seen date falls within `recently_licensed_years`.
    pub recently_licensed_only: bool,
    pub recently_licensed_years: u32,
}

impl Default for HamFilter {
    fn default() -> Self {
        Self {
            active: true,
            expired: false,
            canceled: false,
            terminated: false,
            technician: true,
            general: true,
            extra: true,
            advanced: true,
            novice: true,
            technician_plus: true,
            no_class: true,
            recently_licensed_only: false,
            recently_licensed_years: 2,
        }
    }
}

/// What the local catalog holds and where it came from. Counts of addresses cover active
/// licenses only.
#[derive(Clone, Debug, Default)]
pub struct HamCatalogMetadata {
    /// Creation date of the FCC data set, from its `counts` file, when known.
    pub source_created_at: Option<String>,
    /// Unix seconds, UTC.
    pub pulled_at_unix: Option<i64>,
    /// Unix seconds, UTC.
    pub imported_at_unix: Option<i64>,
    pub source: Option<String>,
    pub license_count: u64,
    pub active_count: u64,
    pub geocoded_address_count: u64,
    pub total_address_count: u64,
    pub last_error: Option<String>,
}

/// One geocoded license. The address is the mailing address on file, not an antenna site.
#[derive(Clone, Debug)]
pub struct HamLicense {
    pub uls_id: i64,
    pub callsign: String,
    /// FCC status code (A, E, C or T); see `status_label`.
    pub status: String,
    /// FCC operator-class code; see `class_label`.
    pub operator_class: String,
    /// Current grant date; renewals advance it, so it does not show when the licensee started.
    pub grant_date: Option<String>,
    /// Earliest date in the license's ULS history (see `import_hs`), `YYYY-MM-DD`.
    pub first_seen_date: Option<String>,
    pub expired_date: Option<String>,
    pub entity_name: String,
    pub street: String,
    pub city: String,
    pub state: String,
    pub zip: String,
    pub lat: f64,
    pub lon: f64,
    /// Geocoder's match quality for the address.
    pub location_quality: String,
}

impl HamLicense {
    pub fn class_label(&self) -> &'static str {
        class_label(&self.operator_class)
    }

    pub fn status_label(&self) -> &'static str {
        status_label(&self.status)
    }

    /// "street, city state zip" with any blank part left out.
    pub fn display_address(&self) -> String {
        let locality = [self.city.as_str(), self.state.as_str(), self.zip.as_str()]
            .into_iter()
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        [self.street.as_str(), locality.as_str()]
            .into_iter()
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// One map marker: a single location or a cluster of licenses.
///
/// The bounds are the cluster's grid cell (a point for an unclustered marker); `lat`/`lon` is
/// the average position of its members.
#[derive(Clone, Debug)]
pub struct HamMarker {
    pub lat: f64,
    pub lon: f64,
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
    pub license_count: usize,
    pub address_count: usize,
    /// Distinct coordinates among the members.
    pub location_count: usize,
    /// The smallest callsign and, independently, the smallest class code among the members
    /// (SQL `MIN`), so the two need not belong to the same license.
    pub representative_callsign: String,
    pub representative_operator_class: String,
    /// The full record, set only when the marker holds exactly one license.
    pub single: Option<HamLicense>,
}

/// A callsign search hit. Unlike `HamLicense`, the address may not be geocoded yet, so
/// `lat`/`lon` can be absent.
#[derive(Clone, Debug)]
pub struct HamCallsignMatch {
    pub uls_id: i64,
    pub callsign: String,
    pub status: String,
    pub operator_class: String,
    pub entity_name: String,
    pub street: String,
    pub city: String,
    pub state: String,
    pub zip: String,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub location_quality: String,
}

impl HamCallsignMatch {
    pub fn status_label(&self) -> &'static str {
        status_label(&self.status)
    }

    pub fn class_label(&self) -> &'static str {
        class_label(&self.operator_class)
    }

    pub fn display_address(&self) -> String {
        let locality = [self.city.as_str(), self.state.as_str(), self.zip.as_str()]
            .into_iter()
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        [self.street.as_str(), locality.as_str()]
            .into_iter()
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Converts to a `HamLicense`, or `None` when there is no location. The grant, first-seen
    /// and expiry dates are not carried by a search hit and come back empty.
    pub fn as_geocoded_license(&self) -> Option<HamLicense> {
        Some(HamLicense {
            uls_id: self.uls_id,
            callsign: self.callsign.clone(),
            status: self.status.clone(),
            operator_class: self.operator_class.clone(),
            grant_date: None,
            first_seen_date: None,
            expired_date: None,
            entity_name: self.entity_name.clone(),
            street: self.street.clone(),
            city: self.city.clone(),
            state: self.state.clone(),
            zip: self.zip.clone(),
            lat: self.lat?,
            lon: self.lon?,
            location_quality: self.location_quality.clone(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedAddress {
    pub street: String,
    pub city: String,
    pub state: String,
    pub zip: String,
}

/// Splits a one-line US address ending in "ST 12345" (or ZIP+4) into street, city, state and ZIP.
///
/// Returns `None` unless it ends in a ZIP and a two-letter state with at least a street and a
/// city. A comma before the city is used when present; otherwise the last street-type word
/// (optionally followed by a directional) is taken as the end of the street, and failing that
/// the final word is the city, extended backwards over common leading words of multi-word city
/// names ("New York", "Los Angeles", "Salt Lake City"). A multi-word city outside that list,
/// written without a comma after a street with no recognised suffix, is still split wrongly;
/// that is inherently ambiguous.
pub fn parse_full_address(input: &str) -> Option<ParsedAddress> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.len() < 3 {
        return None;
    }

    let last_token = tokens.last()?.trim_matches(',');
    let is_zip = (last_token.len() == 5 && last_token.chars().all(|c| c.is_ascii_digit()))
        || (last_token.len() == 10
            && last_token.as_bytes()[5] == b'-'
            && last_token[..5].chars().all(|c| c.is_ascii_digit())
            && last_token[6..].chars().all(|c| c.is_ascii_digit()));
    if !is_zip {
        return None;
    }
    let zip = last_token.to_string();

    let state_token = tokens[tokens.len() - 2].trim_matches(',');
    if state_token.len() != 2 || !state_token.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let state = state_token.to_uppercase();

    let remaining_tokens = &tokens[..tokens.len() - 2];
    if remaining_tokens.is_empty() {
        return None;
    }
    let remaining_str = remaining_tokens.join(" ");
    let clean_remaining_str = remaining_str.trim_end_matches(',').trim();

    let (street, city) = if let Some(last_comma_idx) = clean_remaining_str.rfind(',') {
        let st = clean_remaining_str[..last_comma_idx]
            .trim()
            .trim_matches(',');
        let ct = clean_remaining_str[last_comma_idx + 1..]
            .trim()
            .trim_matches(',');
        (st.to_string(), ct.to_string())
    } else {
        const SUFFIXES: &[&str] = &[
            "AVE",
            "AVENUE",
            "ST",
            "STREET",
            "RD",
            "ROAD",
            "BLVD",
            "BOULEVARD",
            "DR",
            "DRIVE",
            "LN",
            "LANE",
            "WAY",
            "CT",
            "COURT",
            "PL",
            "PLACE",
            "CIR",
            "CIRCLE",
            "HWY",
            "HIGHWAY",
            "PKWY",
            "PARKWAY",
            "TRL",
            "TRAIL",
            "RUN",
            "PATH",
            "LOOP",
            "TER",
            "TERRACE",
            "ROW",
        ];
        const DIRECTIONALS: &[&str] = &["N", "S", "E", "W", "NE", "NW", "SE", "SW"];

        let mut suffix_idx = None;
        for (i, tok) in remaining_tokens.iter().enumerate() {
            let clean = tok.trim_matches(',').to_uppercase();
            if SUFFIXES.contains(&clean.as_str()) {
                suffix_idx = Some(i);
            }
        }

        if let Some(idx) = suffix_idx {
            let mut end_street_idx = idx;
            if idx + 1 < remaining_tokens.len() {
                let next_clean = remaining_tokens[idx + 1].trim_matches(',').to_uppercase();
                if DIRECTIONALS.contains(&next_clean.as_str()) {
                    end_street_idx = idx + 1;
                }
            }

            if end_street_idx + 1 < remaining_tokens.len() {
                let st = remaining_tokens[..=end_street_idx].join(" ");
                let ct = remaining_tokens[end_street_idx + 1..].join(" ");
                (
                    st.trim_matches(',').trim().to_string(),
                    ct.trim_matches(',').trim().to_string(),
                )
            } else {
                let st = remaining_tokens[..remaining_tokens.len() - 1].join(" ");
                let ct = remaining_tokens.last().unwrap().to_string();
                (
                    st.trim_matches(',').trim().to_string(),
                    ct.trim_matches(',').trim().to_string(),
                )
            }
        } else if remaining_tokens.len() >= 2 {
            // No comma and no street suffix: the city is the last word, extended backwards over
            // common leading words of multi-word city names ("New York", "Los Angeles"), always
            // leaving at least one token for the street.
            const CITY_PREFIXES: &[&str] = &[
                "NEW", "LOS", "LAS", "SAN", "SANTA", "SAINT", "FORT", "FT", "MOUNT", "MT", "PORT",
                "LAKE", "EL", "NORTH", "SOUTH", "EAST", "WEST", "ST", "SALT", "ANN", "GRAND",
                "BATON", "SIOUX", "COLORADO", "CORPUS", "PALM", "WINSTON", "VIRGINIA", "OKLAHOMA",
                "KANSAS", "JERSEY", "SPRING",
            ];
            let mut city_start = remaining_tokens.len() - 1;
            while city_start > 1
                && CITY_PREFIXES.contains(
                    &remaining_tokens[city_start - 1]
                        .trim_matches(',')
                        .to_uppercase()
                        .as_str(),
                )
            {
                city_start -= 1;
            }
            let st = remaining_tokens[..city_start].join(" ");
            let ct = remaining_tokens[city_start..].join(" ");
            (
                st.trim_matches(',').trim().to_string(),
                ct.trim_matches(',').trim().to_string(),
            )
        } else {
            return None;
        }
    };

    let street = street.trim_matches(',').trim().to_string();
    let city = city.trim_matches(',').trim().to_string();

    if street.is_empty() || city.is_empty() {
        return None;
    }

    Some(ParsedAddress {
        street,
        city,
        state,
        zip,
    })
}

/// Fields of the advanced search box. Blank fields are ignored; see `is_empty`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdvancedSearchQuery {
    pub callsign: String,
    pub name: String,
    pub address: String,
    pub city: String,
    pub county: String,
    pub state: String,
    pub zip: String,
    pub latlon: String,
    pub node: String,
}

impl AdvancedSearchQuery {
    pub fn is_empty(&self) -> bool {
        self.callsign.trim().is_empty()
            && self.name.trim().is_empty()
            && self.address.trim().is_empty()
            && self.city.trim().is_empty()
            && self.county.trim().is_empty()
            && self.state.trim().is_empty()
            && self.zip.trim().is_empty()
            && self.latlon.trim().is_empty()
            && self.node.trim().is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LocationMatch {
    pub label: String,
    pub description: String,
    pub lat: f64,
    pub lon: f64,
    pub zoom: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct NodeMatch {
    pub id: crate::graph::models::NodeId,
    pub name: String,
    pub shortname: Option<String>,
    pub lat: f64,
    pub lon: f64,
}

#[derive(Clone, Debug)]
pub enum SearchResult {
    Ham(HamCallsignMatch),
    Location(LocationMatch),
    Node(NodeMatch),
}

/// A lon/lat box in degrees. Does not handle crossing the antimeridian: `west` must be less
/// than `east`.
#[derive(Clone, Copy, Debug)]
pub struct HamBounds {
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
}

/// Location of the catalog SQLite file under `cache_override`, or the platform cache directory
/// (temp dir if none). Does not create anything.
pub fn database_path(cache_override: Option<&Path>) -> PathBuf {
    let root = cache_override.map(Path::to_path_buf).unwrap_or_else(|| {
        ProjectDirs::from("com", "ridgecast", "ridgecast")
            .map(|directories| directories.cache_dir().to_path_buf())
            .unwrap_or_else(|| std::env::temp_dir().join("ridgecast"))
    });
    root.join("amateur").join("amateur.sqlite")
}

/// Creates the directory, file and any missing tables or columns. Safe to call repeatedly; it
/// also migrates older catalogs (see `create_schema`).
pub fn initialize_database(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating amateur cache directory {}", parent.display()))?;
    }
    let conn = open_connection(path)?;
    create_schema(&conn)?;
    Ok(())
}

/// Opens a connection in WAL mode so map queries can read while an import or geocode writes.
/// The 30 s busy timeout covers a concurrent writer's commit. Each caller opens its own
/// connection; none is shared across threads.
fn open_connection(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)
        .with_context(|| format!("opening amateur catalog {}", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA temp_store=MEMORY;
         PRAGMA foreign_keys=OFF;",
    )?;
    Ok(conn)
}

/// Creates the tables and indexes if absent. The `*_rtree` tables are SQLite R-tree indexes
/// used for viewport queries. A catalog from before `first_seen_date` existed gets the column,
/// back-filled from `grant_date`.
fn create_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS metadata (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS address (
             address_id INTEGER PRIMARY KEY,
             normalized TEXT NOT NULL UNIQUE,
             street TEXT NOT NULL,
             city TEXT NOT NULL,
             state TEXT NOT NULL,
             zip TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS geocode (
             address_id INTEGER PRIMARY KEY,
             provider TEXT NOT NULL,
             provider_version TEXT NOT NULL,
             status TEXT NOT NULL,
             lat REAL,
             lon REAL,
             quality TEXT NOT NULL,
             matched_address TEXT,
             attempted_at_unix INTEGER NOT NULL
         );
         CREATE VIRTUAL TABLE IF NOT EXISTS geocode_rtree USING rtree(
             address_id,
             min_lon, max_lon,
             min_lat, max_lat
         );
         CREATE TABLE IF NOT EXISTS zip_centroid (
             zip_id INTEGER PRIMARY KEY,
             zip TEXT NOT NULL UNIQUE,
             lat REAL NOT NULL,
             lon REAL NOT NULL
         );
         CREATE VIRTUAL TABLE IF NOT EXISTS zip_centroid_rtree USING rtree(
             zip_id,
             min_lon, max_lon,
             min_lat, max_lat
         );
         CREATE TABLE IF NOT EXISTS license (
             uls_id INTEGER PRIMARY KEY,
             callsign TEXT NOT NULL,
             status TEXT NOT NULL,
             radio_service TEXT NOT NULL,
             grant_date TEXT,
             first_seen_date TEXT,
             expired_date TEXT,
             operator_class TEXT NOT NULL DEFAULT '',
             entity_name TEXT NOT NULL DEFAULT '',
             address_id INTEGER
         );
         CREATE INDEX IF NOT EXISTS license_callsign_idx
             ON license(callsign COLLATE NOCASE);
         CREATE INDEX IF NOT EXISTS license_address_idx
             ON license(address_id);
         CREATE INDEX IF NOT EXISTS address_zip_idx ON address(zip);",
    )?;
    let has_first_seen = {
        let mut stmt = conn.prepare("PRAGMA table_info(license)")?;
        let columns = stmt.query_map([], |row| row.get::<_, String>(1))?;
        columns
            .filter_map(std::result::Result::ok)
            .any(|column| column == "first_seen_date")
    };
    if !has_first_seen {
        conn.execute_batch(
            "ALTER TABLE license ADD COLUMN first_seen_date TEXT;
             UPDATE license SET first_seen_date = grant_date;
             DROP INDEX IF EXISTS license_filter_idx;",
        )?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS license_filter_idx
             ON license(status, operator_class, first_seen_date);",
    )?;
    Ok(())
}

/// Reads the catalog summary, creating an empty catalog first if none exists. Runs several
/// COUNT queries over the license table, so call it from a worker, not the UI thread.
pub fn load_metadata(path: &Path) -> Result<HamCatalogMetadata> {
    initialize_database(path)?;
    let conn = open_connection(path)?;
    let get = |key: &str| -> Result<Option<String>> {
        Ok(conn
            .query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?)
    };
    let parse_i64 =
        |key: &str| -> Result<Option<i64>> { Ok(get(key)?.and_then(|value| value.parse().ok())) };
    let count = |sql: &str| -> Result<u64> {
        Ok(conn.query_row(sql, [], |row| row.get::<_, i64>(0))? as u64)
    };

    Ok(HamCatalogMetadata {
        source_created_at: get("source_created_at")?,
        pulled_at_unix: parse_i64("pulled_at_unix")?,
        imported_at_unix: parse_i64("imported_at_unix")?,
        source: get("source")?,
        license_count: count("SELECT COUNT(*) FROM license")?,
        active_count: count("SELECT COUNT(*) FROM license WHERE status = 'A'")?,
        geocoded_address_count: count(
            "SELECT COUNT(DISTINCT l.address_id)
             FROM license l
             JOIN geocode g ON g.address_id = l.address_id
             WHERE l.status = 'A' AND g.lat IS NOT NULL AND g.lon IS NOT NULL",
        )?,
        total_address_count: count(
            "SELECT COUNT(DISTINCT address_id)
             FROM license
             WHERE status = 'A' AND address_id IS NOT NULL",
        )?,
        last_error: get("last_error")?,
    })
}

/// Replaces the license table from extracted FCC files (`HD.dat`, `AM.dat`, `EN.dat`,
/// `HS.dat`, optional `counts`). Long-running, blocking I/O: run on a worker thread.
///
/// The new table is built as `license_next` inside one transaction and swapped in by
/// `finish_import`, so a failure leaves the previous catalog intact. Addresses and geocodes are
/// kept. `progress` receives a stage name and a running record count.
pub fn import_directory(
    database: &Path,
    source_dir: &Path,
    mut progress: impl FnMut(&str, usize),
) -> Result<HamCatalogMetadata> {
    let hd = source_dir.join("HD.dat");
    let am = source_dir.join("AM.dat");
    let en = source_dir.join("EN.dat");
    let hs = source_dir.join("HS.dat");
    for required in [&hd, &am, &en, &hs] {
        if !required.is_file() {
            return Err(anyhow!("missing FCC data file {}", required.display()));
        }
    }

    initialize_database(database)?;
    let mut conn = open_connection(database)?;
    prepare_import(&conn)?;
    {
        let tx = conn.transaction()?;
        import_hd(&tx, BufReader::new(File::open(hd)?), &mut progress)?;
        import_am(&tx, BufReader::new(File::open(am)?), &mut progress)?;
        import_hs(&tx, BufReader::new(File::open(hs)?), &mut progress)?;
        import_en(&tx, BufReader::new(File::open(en)?), &mut progress)?;
        tx.commit()?;
    }

    let source_created = std::fs::read_to_string(source_dir.join("counts"))
        .ok()
        .and_then(|text| parse_counts_created_at(&text));
    finish_import(
        &mut conn,
        source_created.as_deref(),
        &format!("Local FCC files: {}", source_dir.display()),
    )?;
    load_metadata(database)
}

/// Same as `import_directory` but reads the four tables straight from the downloaded FCC ZIP.
/// Blocking and long-running: run on a worker thread.
pub fn import_zip(
    database: &Path,
    archive_path: &Path,
    mut progress: impl FnMut(&str, usize),
) -> Result<HamCatalogMetadata> {
    initialize_database(database)?;
    let file = File::open(archive_path)
        .with_context(|| format!("opening FCC archive {}", archive_path.display()))?;
    let mut archive = zip::ZipArchive::new(file).context("reading FCC ZIP archive")?;
    let counts_created = read_zip_text(&mut archive, "counts")
        .ok()
        .and_then(|text| parse_counts_created_at(&text));

    let mut conn = open_connection(database)?;
    prepare_import(&conn)?;
    {
        let tx = conn.transaction()?;
        {
            let entry = archive
                .by_name("HD.dat")
                .context("HD.dat missing from FCC archive")?;
            import_hd(&tx, BufReader::new(entry), &mut progress)?;
        }
        {
            let entry = archive
                .by_name("AM.dat")
                .context("AM.dat missing from FCC archive")?;
            import_am(&tx, BufReader::new(entry), &mut progress)?;
        }
        {
            let entry = archive
                .by_name("HS.dat")
                .context("HS.dat missing from FCC archive")?;
            import_hs(&tx, BufReader::new(entry), &mut progress)?;
        }
        {
            let entry = archive
                .by_name("EN.dat")
                .context("EN.dat missing from FCC archive")?;
            import_en(&tx, BufReader::new(entry), &mut progress)?;
        }
        tx.commit()?;
    }

    finish_import(&mut conn, counts_created.as_deref(), FCC_AMATEUR_URL)?;
    load_metadata(database)
}

/// The largest metadata entry we will unpack from an FCC or Census archive.
///
/// These entries are a `counts` line and a gazetteer table -- kilobytes and a
/// few megabytes respectively. The cap exists because a ZIP entry declares its
/// uncompressed size and `read_to_end` will honour whatever it actually
/// streams: a highly compressible entry a few kilobytes on disk can expand
/// without bound, and these archives are opened straight from a file the user
/// was handed or a URL, not from anything we produced.
const MAX_ARCHIVE_TEXT_BYTES: u64 = 256 * 1024 * 1024;

/// Reads a small text entry, failing rather than allocating past `MAX_ARCHIVE_TEXT_BYTES`.
/// Invalid UTF-8 is replaced, not rejected.
fn read_zip_text(archive: &mut zip::ZipArchive<File>, name: &str) -> Result<String> {
    let entry = archive.by_name(name)?;
    let mut bytes = Vec::new();
    entry
        .take(MAX_ARCHIVE_TEXT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ARCHIVE_TEXT_BYTES {
        return Err(anyhow!("{name} is larger than this import supports"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Starts a fresh staging table; any leftover from an interrupted import is dropped.
fn prepare_import(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS license_next;
         CREATE TABLE license_next (
             uls_id INTEGER PRIMARY KEY,
             callsign TEXT NOT NULL,
             status TEXT NOT NULL,
             radio_service TEXT NOT NULL,
             grant_date TEXT,
             first_seen_date TEXT,
             expired_date TEXT,
             operator_class TEXT NOT NULL DEFAULT '',
             entity_name TEXT NOT NULL DEFAULT '',
             address_id INTEGER
         );",
    )?;
    Ok(())
}

/// Loads license headers (callsign, status, dates) from `HD.dat`, pipe-separated. Must run
/// first: the later stages only `UPDATE` rows this creates. `first_seen_date` starts equal to
/// the grant date (`?5` is bound twice) and is lowered by `import_hs`.
fn import_hd(
    tx: &Transaction<'_>,
    mut reader: impl BufRead,
    progress: &mut impl FnMut(&str, usize),
) -> Result<()> {
    let mut insert = tx.prepare_cached(
        "INSERT OR REPLACE INTO license_next
         (uls_id, callsign, status, radio_service, grant_date, first_seen_date, expired_date)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
    )?;
    let mut line = Vec::new();
    let mut count = 0usize;
    while read_lossy_line(&mut reader, &mut line)? {
        let text = String::from_utf8_lossy(&line);
        let fields: Vec<&str> = text.trim_end_matches(['\r', '\n']).split('|').collect();
        if fields.len() > 8
            && fields[0] == "HD"
            && let Ok(uls_id) = fields[1].parse::<i64>()
        {
            insert.execute(params![
                uls_id,
                fields[4].trim(),
                fields[5].trim(),
                fields[6].trim(),
                normalize_fcc_date(fields[7]),
                normalize_fcc_date(fields[8]),
            ])?;
            count += 1;
            if count.is_multiple_of(50_000) {
                progress("Reading license headers", count);
            }
        }
    }
    progress("Reading license headers", count);
    Ok(())
}

/// Fills operator class from `AM.dat`; rows for unknown licenses update nothing.
fn import_am(
    tx: &Transaction<'_>,
    mut reader: impl BufRead,
    progress: &mut impl FnMut(&str, usize),
) -> Result<()> {
    let mut update =
        tx.prepare_cached("UPDATE license_next SET operator_class = ?2 WHERE uls_id = ?1")?;
    let mut line = Vec::new();
    let mut count = 0usize;
    while read_lossy_line(&mut reader, &mut line)? {
        let text = String::from_utf8_lossy(&line);
        let fields: Vec<&str> = text.trim_end_matches(['\r', '\n']).split('|').collect();
        if fields.len() > 5
            && fields[0] == "AM"
            && let Ok(uls_id) = fields[1].parse::<i64>()
        {
            update.execute(params![uls_id, fields[5].trim()])?;
            count += 1;
            if count.is_multiple_of(50_000) {
                progress("Reading operator classes", count);
            }
        }
    }
    progress("Reading operator classes", count);
    Ok(())
}

/// The current HD grant date is also advanced by renewals, so it cannot by
/// itself identify newly licensed operators.  HS contains the ULS history.
/// Its earliest recorded event is used as the best public-data approximation
/// of when this license first appeared.
fn import_hs(
    tx: &Transaction<'_>,
    mut reader: impl BufRead,
    progress: &mut impl FnMut(&str, usize),
) -> Result<()> {
    let mut update = tx.prepare_cached(
        "UPDATE license_next
         SET first_seen_date = CASE
             WHEN first_seen_date IS NULL OR ?2 < first_seen_date THEN ?2
             ELSE first_seen_date
         END
         WHERE uls_id = ?1",
    )?;
    let mut line = Vec::new();
    let mut count = 0usize;
    while read_lossy_line(&mut reader, &mut line)? {
        let text = String::from_utf8_lossy(&line);
        let fields: Vec<&str> = text.trim_end_matches(['\r', '\n']).split('|').collect();
        if fields.len() > 5
            && fields[0] == "HS"
            && let (Ok(uls_id), Some(date)) =
                (fields[1].parse::<i64>(), normalize_fcc_date(fields[4]))
        {
            update.execute(params![uls_id, date])?;
            count += 1;
            if count.is_multiple_of(100_000) {
                progress("Reading license history", count);
            }
        }
    }
    progress("Reading license history", count);
    Ok(())
}

/// Fills entity name and mailing address from `EN.dat`. Addresses are deduplicated by their
/// normalized form so a household with many licenses geocodes once; a license with no street
/// keeps a null `address_id` and never appears on the map.
fn import_en(
    tx: &Transaction<'_>,
    mut reader: impl BufRead,
    progress: &mut impl FnMut(&str, usize),
) -> Result<()> {
    let mut insert_address = tx.prepare_cached(
        "INSERT OR IGNORE INTO address
         (normalized, street, city, state, zip)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    let mut address_id =
        tx.prepare_cached("SELECT address_id FROM address WHERE normalized = ?1")?;
    let mut update_with_address = tx.prepare_cached(
        "UPDATE license_next
         SET entity_name = ?2, address_id = ?3
         WHERE uls_id = ?1",
    )?;
    let mut update_without_address =
        tx.prepare_cached("UPDATE license_next SET entity_name = ?2 WHERE uls_id = ?1")?;

    let mut line = Vec::new();
    let mut count = 0usize;
    while read_lossy_line(&mut reader, &mut line)? {
        let text = String::from_utf8_lossy(&line);
        let fields: Vec<&str> = text.trim_end_matches(['\r', '\n']).split('|').collect();
        if fields.len() > 18
            && fields[0] == "EN"
            && let Ok(uls_id) = fields[1].parse::<i64>()
        {
            let entity_name = fields[7].trim();
            let street = fields[15].trim();
            let city = fields[16].trim();
            let state = fields[17].trim();
            let zip = fields[18].trim();
            if street.is_empty() {
                update_without_address.execute(params![uls_id, entity_name])?;
            } else {
                let normalized = normalize_address(street, city, state, zip);
                insert_address.execute(params![normalized, street, city, state, zip])?;
                let id: i64 = address_id.query_row([&normalized], |row| row.get(0))?;
                update_with_address.execute(params![uls_id, entity_name, id])?;
            }
            count += 1;
            if count.is_multiple_of(50_000) {
                progress("Reading names and addresses", count);
            }
        }
    }
    progress("Reading names and addresses", count);
    Ok(())
}

/// Atomically swaps `license_next` in as `license`, rebuilds its indexes and stamps the
/// metadata (clearing any earlier `last_error`). Import time and pull time are the same here.
fn finish_import(
    conn: &mut Connection,
    source_created_at: Option<&str>,
    source: &str,
) -> Result<()> {
    let now = unix_now();
    let tx = conn.transaction()?;
    tx.execute_batch(
        "DROP TABLE license;
         ALTER TABLE license_next RENAME TO license;
         CREATE INDEX license_callsign_idx ON license(callsign COLLATE NOCASE);
         CREATE INDEX license_filter_idx ON license(status, operator_class, first_seen_date);
         CREATE INDEX license_address_idx ON license(address_id);",
    )?;
    set_metadata_tx(&tx, "imported_at_unix", &now.to_string())?;
    set_metadata_tx(&tx, "pulled_at_unix", &now.to_string())?;
    set_metadata_tx(&tx, "source", source)?;
    set_metadata_tx(&tx, "last_error", "")?;
    if let Some(created) = source_created_at {
        set_metadata_tx(&tx, "source_created_at", created)?;
    }
    tx.commit()?;
    Ok(())
}

fn set_metadata_tx(tx: &Transaction<'_>, key: &str, value: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO metadata(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Best-effort: records a failure message for display; storage errors are ignored.
pub fn store_last_error(database: &Path, error: &str) {
    if let Ok(mut conn) = open_connection(database)
        && let Ok(tx) = conn.transaction()
    {
        let _ = set_metadata_tx(&tx, "last_error", error);
        let _ = tx.commit();
    }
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

/// Parses "lat, lon" (comma and/or space separated). Does not range-check.
fn parse_latlon(input: &str) -> Option<(f64, f64)> {
    let parts: Vec<&str> = input.split([',', ' ']).filter(|s| !s.is_empty()).collect();
    if parts.len() == 2
        && let (Ok(lat), Ok(lon)) = (parts[0].parse::<f64>(), parts[1].parse::<f64>())
    {
        return Some((lat, lon));
    }
    None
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

/// Joins the street/city/state/zip search fields into one line and sends it to the Census
/// geocoder. Blocking network call.
fn geocode_external_census(query: &AdvancedSearchQuery) -> Vec<LocationMatch> {
    let oneline = format!(
        "{} {} {} {}",
        query.address.trim(),
        query.city.trim(),
        query.state.trim(),
        query.zip.trim()
    );
    match geocode_one_line_with_admission(&oneline, || download_tracker::begin_download().is_some())
    {
        GeocodeOutcome::Matched(matches) => matches,
        GeocodeOutcome::NoMatch | GeocodeOutcome::Unreachable(_) => Vec::new(),
    }
}

/// What a Census address lookup found.
///
/// "No match" and "could not reach the service" are kept apart on purpose. The
/// first is the ordinary answer for anything that is not a street address and
/// needs no comment; the second means a caller's whole approach just stopped
/// working, and collapsing them into an empty list hides that.
#[derive(Debug, Clone, PartialEq)]
pub enum GeocodeOutcome {
    /// At least one address matched.
    Matched(Vec<LocationMatch>),
    /// The service answered and knows of no such address. Expected for a city,
    /// a landmark or a business: the Census locator indexes street addresses
    /// only.
    NoMatch,
    /// The service could not be reached, or answered with something unreadable.
    Unreachable(String),
}

/// Looks up a free-form US street address with the Census geocoder.
///
/// Address-level only. A city name, landmark or business name is a [`NoMatch`],
/// which is a limit of the data source rather than a fault.
///
/// Network-bound and blocking, with a short timeout.
///
/// [`NoMatch`]: GeocodeOutcome::NoMatch
pub fn geocode_one_line_detailed(address: &str) -> GeocodeOutcome {
    geocode_one_line_with_admission(address, || true)
}

fn geocode_one_line_with_admission(address: &str, admit: impl FnOnce() -> bool) -> GeocodeOutcome {
    let mut results = Vec::new();
    let trimmed = address.trim();
    if trimmed.is_empty() {
        return GeocodeOutcome::NoMatch;
    }

    let client = match reqwest::blocking::Client::builder()
        .user_agent("RidgeCast/0.1 Location search")
        .timeout(std::time::Duration::from_secs(5))
        .build()
    {
        Ok(c) => c,
        Err(error) => {
            return GeocodeOutcome::Unreachable(format!("could not build an HTTP client: {error}"));
        }
    };

    let url = "https://geocoding.geo.census.gov/geocoder/locations/onelineaddress";
    let query_params = [
        ("address", trimmed),
        ("benchmark", "Public_AR_Current"),
        ("format", "json"),
    ];

    #[derive(serde::Deserialize)]
    struct CensusResponse {
        result: Option<CensusResult>,
    }
    #[derive(serde::Deserialize)]
    struct CensusResult {
        #[serde(rename = "addressMatches")]
        address_matches: Option<Vec<CensusMatch>>,
    }
    #[derive(serde::Deserialize)]
    struct CensusMatch {
        #[serde(rename = "matchedAddress")]
        matched_address: String,
        coordinates: CensusCoords,
    }
    #[derive(serde::Deserialize)]
    struct CensusCoords {
        x: f64,
        y: f64,
    }

    let request = client.get(url).query(&query_params);
    if !admit() {
        return GeocodeOutcome::NoMatch;
    }
    let response = match request.send() {
        Ok(response) => response,
        Err(error) => {
            return GeocodeOutcome::Unreachable(format!(
                "could not reach the Census geocoder: {error}"
            ));
        }
    };
    let json = match response.json::<CensusResponse>() {
        Ok(json) => json,
        Err(error) => {
            return GeocodeOutcome::Unreachable(format!(
                "the Census geocoder returned something unreadable: {error}"
            ));
        }
    };
    if let Some(res) = json.result
        && let Some(matches) = res.address_matches
    {
        for m in matches {
            results.push(LocationMatch {
                label: m.matched_address,
                description: "Census Geocoder".to_string(),
                lat: m.coordinates.y,
                lon: m.coordinates.x,
                zoom: Some(15.0),
            });
        }
    }

    if results.is_empty() {
        GeocodeOutcome::NoMatch
    } else {
        GeocodeOutcome::Matched(results)
    }
}

/// Matches only, for callers that treat "no match" and "unreachable" alike.
pub fn geocode_one_line(address: &str) -> Vec<LocationMatch> {
    match geocode_one_line_detailed(address) {
        GeocodeOutcome::Matched(matches) => matches,
        GeocodeOutcome::NoMatch | GeocodeOutcome::Unreachable(_) => Vec::new(),
    }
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
    search_advanced_with_geocoder(database, query, limit, geocode_external_census)
}

fn search_advanced_with_geocoder(
    database: &Path,
    query: &AdvancedSearchQuery,
    limit: usize,
    geocoder: impl FnOnce(&AdvancedSearchQuery) -> Vec<LocationMatch>,
) -> Result<Vec<SearchResult>> {
    let mut results = Vec::new();

    let has_ham_criteria = !query.callsign.trim().is_empty() || !query.name.trim().is_empty();

    if !query.latlon.trim().is_empty()
        && let Some((lat, lon)) = parse_latlon(&query.latlon)
    {
        results.push(SearchResult::Location(LocationMatch {
            label: format!("Coordinate: {:.4}, {:.4}", lat, lon),
            description: "Map Coordinates".to_string(),
            lat,
            lon,
            zoom: None,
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
            sql.push_str(&format!(" AND {column} LIKE ?{p_idx} COLLATE NOCASE"));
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
            " ORDER BY l.callsign COLLATE NOCASE LIMIT {limit}"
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

                if !query.address.trim().is_empty() {
                    sql.push_str(&format!(" AND a.street LIKE ?{p_idx} COLLATE NOCASE"));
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

                sql.push_str(&format!(" LIMIT {limit}"));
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
                            zoom: Some(15.0),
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
                        zoom: Some(13.0),
                    }));
                }
            }

            if !query.state.trim().is_empty()
                && query.address.trim().is_empty()
                && query.city.trim().is_empty()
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

    Ok(results)
}

/// Downloads the national FCC amateur ZIP (hundreds of MB) into `cache_dir` and returns its
/// path. Blocking: run on a worker thread.
///
/// Streams to `l_amat.download` and renames over `l_amat.zip` only when complete, so a partial
/// download never replaces a good archive. Registers with the download tracker, which is also
/// how it is cancelled or refused when downloads are offline. `progress` gets bytes so far and
/// the total when the server reports one.
pub fn download_fcc_archive(
    cache_dir: &Path,
    mut progress: impl FnMut(usize, Option<usize>),
) -> Result<PathBuf> {
    let ticket = download_tracker::begin_download()
        .ok_or_else(|| anyhow!("downloads are offline or canceled"))?;
    std::fs::create_dir_all(cache_dir)?;
    let temporary = cache_dir.join("l_amat.download");
    let destination = cache_dir.join("l_amat.zip");
    let client = reqwest::blocking::Client::builder()
        .user_agent("RidgeCast/0.1 FCC amateur database updater")
        .timeout(std::time::Duration::from_secs(30 * 60))
        .build()?;
    if !download_tracker::checkpoint(ticket) {
        return Err(anyhow!("FCC database download canceled"));
    }
    let mut response = client
        .get(FCC_AMATEUR_URL)
        .send()
        .context("downloading FCC amateur database")?
        .error_for_status()
        .context("FCC amateur database download failed")?;
    let total = response.content_length().map(|value| value as usize);
    if !download_tracker::is_cancel_generation_current(ticket.generation()) {
        return Err(anyhow!("FCC database download canceled"));
    }

    let download_id = "fcc-amateur-database".to_string();
    download_tracker::register_download(
        download_id.clone(),
        "FCC amateur license database".to_string(),
        crate::engine::terrain::RasterBounds {
            west: -180.0,
            south: -90.0,
            east: 180.0,
            north: 90.0,
        },
        "National ULS archive".to_string(),
        total,
        Some(FCC_AMATEUR_URL.to_string()),
    );
    let result = (|| -> Result<()> {
        let mut output = File::create(&temporary)?;
        let mut buffer = vec![0u8; 128 * 1024];
        let mut downloaded = 0usize;
        loop {
            if !download_tracker::checkpoint(ticket) {
                return Err(anyhow!("FCC database download canceled"));
            }
            let read = response.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            output.write_all(&buffer[..read])?;
            downloaded += read;
            progress(downloaded, total);
            download_tracker::update_download_progress(&download_id, downloaded);
        }
        output.flush()?;
        if !download_tracker::checkpoint(ticket) {
            return Err(anyhow!("FCC database download canceled"));
        }
        if destination.exists() {
            std::fs::remove_file(&destination)?;
        }
        std::fs::rename(&temporary, &destination)?;
        Ok(())
    })();

    match result {
        Ok(()) => {
            download_tracker::unregister_download(&download_id);
            Ok(destination)
        }
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            download_tracker::mark_download_failed_with_detail(&download_id, error.to_string());
            Err(error)
        }
    }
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
    let width = (bounds.east - bounds.west).abs();
    let height = (bounds.north - bounds.south).abs();
    if width > 20.0 || height > 15.0 {
        return Err(anyhow!(
            "zoom in before finding nearby hams; the current view is too large"
        ));
    }
    let ticket = download_tracker::begin_download()
        .ok_or_else(|| anyhow!("downloads are offline or canceled"))?;
    ensure_zip_centroids(database, ticket, &mut progress)?;
    let center_lat = (bounds.north + bounds.south) * 0.5;
    let lat_margin = margin_km.clamp(0.0, 500.0) / 111.0;
    // Degrees of longitude shrink with latitude; the 0.15 floor stops the margin exploding
    // near the poles.
    let lon_margin = lat_margin / center_lat.to_radians().cos().abs().clamp(0.15, 1.0);
    let search_bounds = HamBounds {
        west: (bounds.west - lon_margin).max(-180.0),
        south: (bounds.south - lat_margin).max(-90.0),
        east: (bounds.east + lon_margin).min(180.0),
        north: (bounds.north + lat_margin).min(90.0),
    };

    let client = reqwest::blocking::Client::builder()
        .user_agent("RidgeCast/0.1 Census batch geocoder")
        .timeout(std::time::Duration::from_secs(300))
        .build()?;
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
    let run_started_unix = unix_now();
    let total = {
        scope_conn.query_row(
            "SELECT COUNT(DISTINCT a.address_id)
             FROM address a
             JOIN license l ON l.address_id = a.address_id
             LEFT JOIN geocode g ON g.address_id = a.address_id
             WHERE (g.address_id IS NULL
                    OR (g.status = 'error' AND g.attempted_at_unix < ?14))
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

    loop {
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

        let mut writer = csv::WriterBuilder::new()
            .has_headers(false)
            .from_writer(Vec::new());
        for (id, street, city, state, zip) in &batch {
            writer.write_record([
                id.to_string(),
                street.to_string(),
                city.to_string(),
                state.to_string(),
                zip.to_string(),
            ])?;
        }
        let csv_bytes = writer.into_inner()?;
        progress(completed, total, "Submitting Census batch");

        let form = reqwest::blocking::multipart::Form::new()
            .text("benchmark", "Public_AR_Current")
            .part(
                "addressFile",
                reqwest::blocking::multipart::Part::bytes(csv_bytes)
                    .file_name("ridgecast-addresses.csv")
                    .mime_str("text/csv")?,
            );
        if !download_tracker::checkpoint(ticket) {
            return Err(anyhow!("Census geocoding canceled"));
        }
        let response = client
            .post("https://geocoding.geo.census.gov/geocoder/locations/addressbatch")
            .multipart(form)
            .send()
            .context("submitting Census geocoder batch")?
            .error_for_status()
            .context("Census geocoder rejected the batch")?;
        let body = response.bytes()?;
        apply_census_results(database, &batch, &body)?;
        completed += batch.len();
        progress(completed, total, "Census geocoding");
    }

    fill_zip_centroids(database)?;
    progress(total, total, "Geocoding complete");
    load_metadata(database)
}

/// Registers a connection-local SQL function `address_is_nearby(zip)` for the geocode queries.
///
/// A ZIP counts as nearby when its centroid lies in `bounds`, or when it shares a 3-digit prefix
/// with one that does. The prefix match deliberately over-includes so PO-box and postal-only
/// ZIPs (which have no centroid) near the view are still geocoded. The function only exists on
/// `conn`, so queries using it must run on that connection.
fn prepare_nearby_zip_scope(conn: &mut Connection, bounds: HamBounds) -> Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS temp.nearby_zip;
         DROP TABLE IF EXISTS temp.nearby_zip_prefix;
         CREATE TEMP TABLE nearby_zip(zip TEXT PRIMARY KEY) WITHOUT ROWID;
         CREATE TEMP TABLE nearby_zip_prefix(prefix TEXT PRIMARY KEY) WITHOUT ROWID;",
    )?;
    conn.execute(
        "INSERT INTO nearby_zip(zip)
         SELECT z.zip
         FROM zip_centroid_rtree r
         JOIN zip_centroid z ON z.zip_id = r.zip_id
         WHERE r.max_lon >= ?1 AND r.min_lon <= ?2
           AND r.max_lat >= ?3 AND r.min_lat <= ?4",
        params![bounds.west, bounds.east, bounds.south, bounds.north],
    )?;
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
                .filter(|zip| zip.len() >= 3)
                .map(|zip| zip[..3].to_string())
                .collect();
            move |context| {
                let value = context.get::<String>(0)?;
                let zip = value.trim().chars().take(5).collect::<String>();
                Ok(nearby_zips.contains(&zip)
                    || (zip.len() >= 3 && nearby_prefixes.contains(&zip[..3])))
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
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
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
fn apply_census_results(
    database: &Path,
    batch: &[(i64, String, String, String, String)],
    body: &[u8],
) -> Result<()> {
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
        let lon = parts.next().and_then(|value| value.parse::<f64>().ok());
        let lat = parts.next().and_then(|value| value.parse::<f64>().ok());
        let status = if match_status.eq_ignore_ascii_case("Match") {
            "match"
        } else if match_status.eq_ignore_ascii_case("Tie") {
            "tie"
        } else {
            "no_match"
        };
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
                attempted_at_unix=excluded.attempted_at_unix",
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
            insert.execute(params![id, status, lat, lon, quality, matched, now])?;
            if let (Some(lat), Some(lon)) = (lat, lon) {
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

/// Canonical key used to deduplicate addresses: whitespace collapsed and upper-cased, with a
/// `v1` prefix so the scheme can change without silently colliding with stored keys.
pub fn normalize_address(street: &str, city: &str, state: &str, zip: &str) -> String {
    fn part(value: &str) -> String {
        value
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_uppercase()
    }
    format!(
        "v1|{}|{}|{}|{}",
        part(street),
        part(city),
        part(state),
        part(zip)
    )
}

/// Converts the FCC's `MM/DD/YYYY` to `YYYY-MM-DD` (sortable as text, which the SQL date
/// comparisons rely on). `None` for blank or malformed input.
fn normalize_fcc_date(value: &str) -> Option<String> {
    let value = value.trim();
    let mut parts = value.split('/');
    let month = parts.next()?.parse::<u32>().ok()?;
    let day = parts.next()?.parse::<u32>().ok()?;
    let year = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

/// Reads one raw line into `buffer`, returning false at end of file. Bytes rather than
/// `read_line` because the FCC files are not guaranteed to be valid UTF-8; callers decode
/// lossily.
fn read_lossy_line(reader: &mut impl BufRead, buffer: &mut Vec<u8>) -> Result<bool> {
    buffer.clear();
    Ok(reader.read_until(b'\n', buffer)? != 0)
}

/// Finds the "File Creation Date:" line in the FCC `counts` file.
fn parse_counts_created_at(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.strip_prefix("File Creation Date:"))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Display name for an FCC license status code ("Unknown" for anything unrecognised).
pub fn status_label(code: &str) -> &'static str {
    match code.trim() {
        "A" => "Active",
        "E" => "Expired",
        "C" => "Canceled",
        "T" => "Terminated",
        _ => "Unknown",
    }
}

/// Display name for an FCC operator-class code. Advanced, Novice and Technician Plus are no
/// longer issued but remain in the data.
pub fn class_label(code: &str) -> &'static str {
    match code.trim() {
        "T" => "Technician",
        "G" => "General",
        "E" => "Amateur Extra",
        "A" => "Advanced",
        "N" => "Novice",
        "P" => "Technician Plus",
        _ => "No operator class",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::download_tracker::{TestOfflineScope, with_cached_downloads_only};

    #[test]
    fn offline_location_search_keeps_cached_matches_without_geocoding() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("amateur.sqlite");
        initialize_database(&database).unwrap();
        let conn = open_connection(&database).unwrap();
        conn.execute(
            "INSERT INTO zip_centroid(zip, lat, lon) VALUES ('98101', 47.61, -122.33)",
            [],
        )
        .unwrap();
        let query = AdvancedSearchQuery {
            address: "123 Main St".to_string(),
            zip: "98101".to_string(),
            ..Default::default()
        };

        // The scope stays local to the test thread, like a Search submitted offline.
        let results = with_cached_downloads_only(|| {
            search_advanced_with_geocoder(&database, &query, 50, |_| {
                panic!("a cached-only search submitted an address for geocoding");
            })
        })
        .unwrap();
        assert!(matches!(&results[..], [SearchResult::Location(result)]
            if result.description == "Zip Center"));
    }

    #[test]
    fn offline_refresh_returns_before_touching_the_archive() {
        let _offline = TestOfflineScope::new();
        let directory = tempfile::tempdir().unwrap();
        let occupied = directory.path().join("occupied");
        std::fs::write(&occupied, b"existing data").unwrap();

        // A file at the cache path prevents the old code from reaching HTTP.
        let error = download_fcc_archive(&occupied, |_, _| unreachable!()).unwrap_err();
        assert_eq!(error.to_string(), "downloads are offline or canceled");
        assert_eq!(std::fs::read(&occupied).unwrap(), b"existing data");
    }

    #[test]
    fn offline_nearby_geocoding_returns_before_loading_the_postal_index() {
        let _offline = TestOfflineScope::new();
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("missing_dir").join("amateur.sqlite");
        let bounds = HamBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        };

        // SQLite rejects this path before the old code can contact Census.
        let error = geocode_missing_nearby(
            &database,
            bounds,
            0.0,
            &HamFilter::default(),
            |_, _, _| unreachable!(),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "downloads are offline or canceled");
        assert!(!database.exists());
    }

    #[test]
    fn active_is_the_only_default_status() {
        let filter = HamFilter::default();
        assert!(filter.active);
        assert!(!filter.expired);
        assert!(!filter.canceled);
        assert!(!filter.terminated);
    }

    #[test]
    fn parses_full_us_addresses() {
        let parsed1 = parse_full_address("555 233RD AVE CityName, WA 95558").unwrap();
        assert_eq!(parsed1.street, "555 233RD AVE");
        assert_eq!(parsed1.city, "CityName");
        assert_eq!(parsed1.state, "WA");
        assert_eq!(parsed1.zip, "95558");

        let parsed2 = parse_full_address("915 NW 45TH ST SEATTLE, WA 98107").unwrap();
        assert_eq!(parsed2.street, "915 NW 45TH ST");
        assert_eq!(parsed2.city, "SEATTLE");
        assert_eq!(parsed2.state, "WA");
        assert_eq!(parsed2.zip, "98107");

        let parsed3 = parse_full_address("123 Main St, Seattle, WA 98101").unwrap();
        assert_eq!(parsed3.street, "123 Main St");
        assert_eq!(parsed3.city, "Seattle");
        assert_eq!(parsed3.state, "WA");
        assert_eq!(parsed3.zip, "98101");

        // No comma and no street suffix: leading words of a multi-word city stay with the city.
        let parsed4 = parse_full_address("100 Broadway New York NY 10001").unwrap();
        assert_eq!(parsed4.street, "100 Broadway");
        assert_eq!(parsed4.city, "New York");
        let parsed5 = parse_full_address("9 Broadway Salt Lake City UT 84101").unwrap();
        assert_eq!(parsed5.street, "9 Broadway");
        assert_eq!(parsed5.city, "Salt Lake City");
        let parsed6 = parse_full_address("100 Broadway Seattle WA 98101").unwrap();
        assert_eq!(parsed6.street, "100 Broadway");
        assert_eq!(parsed6.city, "Seattle");

        assert!(parse_full_address("Just a street name").is_none());
        assert!(parse_full_address("K7WIL").is_none());
    }

    #[test]
    fn normalizes_fcc_dates() {
        assert_eq!(
            normalize_fcc_date("07/21/2017").as_deref(),
            Some("2017-07-21")
        );
        assert_eq!(normalize_fcc_date(""), None);
    }

    #[test]
    fn canonical_address_is_case_and_space_insensitive() {
        assert_eq!(
            normalize_address(" 123  Main St ", "Seattle", "wa", "98101"),
            "v1|123 MAIN ST|SEATTLE|WA|98101"
        );
    }

    #[test]
    fn nearby_scope_excludes_distant_zip_regions() {
        let root = std::env::temp_dir().join(format!(
            "ridgecast-amateur-scope-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let database = root.join("amateur.sqlite");
        initialize_database(&database).unwrap();
        let mut conn = open_connection(&database).unwrap();
        conn.execute(
            "INSERT INTO zip_centroid(zip, lat, lon) VALUES ('98101', 47.61, -122.33)",
            [],
        )
        .unwrap();
        let zip_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO zip_centroid_rtree
             (zip_id, min_lon, max_lon, min_lat, max_lat)
             VALUES (?1, -122.33, -122.33, 47.61, 47.61)",
            [zip_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO zip_centroid(zip, lat, lon) VALUES ('35203', 33.52, -86.81)",
            [],
        )
        .unwrap();
        let zip_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO zip_centroid_rtree
             (zip_id, min_lon, max_lon, min_lat, max_lat)
             VALUES (?1, -86.81, -86.81, 33.52, 33.52)",
            [zip_id],
        )
        .unwrap();

        prepare_nearby_zip_scope(
            &mut conn,
            HamBounds {
                west: -123.0,
                south: 47.0,
                east: -122.0,
                north: 48.0,
            },
        )
        .unwrap();
        let washington: bool = conn
            .query_row("SELECT address_is_nearby('98101')", [], |row| row.get(0))
            .unwrap();
        let washington_po_box_prefix: bool = conn
            .query_row("SELECT address_is_nearby('98199')", [], |row| row.get(0))
            .unwrap();
        let alabama: bool = conn
            .query_row("SELECT address_is_nearby('35203')", [], |row| row.get(0))
            .unwrap();
        assert!(washington);
        assert!(washington_po_box_prefix);
        assert!(!alabama);
        drop(conn);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn imports_and_queries_a_small_catalog() {
        let root = std::env::temp_dir().join(format!(
            "ridgecast-amateur-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join("HD.dat"),
            "HD|1|||K1NEW|A|HA|01/01/2025|01/01/2035|\n",
        )
        .unwrap();
        std::fs::write(source.join("AM.dat"), "AM|1|||K1NEW|T|\n").unwrap();
        std::fs::write(source.join("HS.dat"), "HS|1||K1NEW|01/01/2025|LIISS \n").unwrap();
        let mut entity = vec![""; 30];
        entity[0] = "EN";
        entity[1] = "1";
        entity[4] = "K1NEW";
        entity[7] = "NEW, HAM";
        entity[15] = "123 Main St";
        entity[16] = "Seattle";
        entity[17] = "WA";
        entity[18] = "98101";
        std::fs::write(source.join("EN.dat"), format!("{}\n", entity.join("|"))).unwrap();
        std::fs::write(
            source.join("counts"),
            "File Creation Date: Wed Jan  1 05:00:00 EST 2025\n",
        )
        .unwrap();

        let database = root.join("amateur.sqlite");
        let metadata = import_directory(&database, &source, |_, _| {}).unwrap();
        assert_eq!(metadata.license_count, 1);
        assert_eq!(metadata.active_count, 1);

        let conn = open_connection(&database).unwrap();
        let address_id: i64 = conn
            .query_row("SELECT address_id FROM address", [], |row| row.get(0))
            .unwrap();
        conn.execute(
            "INSERT INTO geocode
             (address_id, provider, provider_version, status, lat, lon, quality,
              attempted_at_unix)
             VALUES (?1, 'test', '1', 'match', 47.61, -122.33, 'Exact', 0)",
            [address_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO geocode_rtree
             (address_id, min_lon, max_lon, min_lat, max_lat)
             VALUES (?1, -122.33, -122.33, 47.61, 47.61)",
            [address_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO address
             (normalized, street, city, state, zip)
             VALUES ('125 main st|seattle|wa|98101',
                     '125 Main St', 'Seattle', 'WA', '98101')",
            [],
        )
        .unwrap();
        let nearby_address_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO license
             (uls_id, callsign, status, radio_service, first_seen_date,
              operator_class, entity_name, address_id)
             VALUES (2, 'K1CLOSE', 'A', 'HA', '2025-01-01',
                     'G', 'CLOSE, HAM', ?1)",
            [nearby_address_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO geocode
             (address_id, provider, provider_version, status, lat, lon, quality,
              attempted_at_unix)
             VALUES (?1, 'test', '1', 'match', 47.6101, -122.3301, 'Exact', 0)",
            [nearby_address_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO geocode_rtree
             (address_id, min_lon, max_lon, min_lat, max_lat)
             VALUES (?1, -122.3301, -122.3301, 47.6101, 47.6101)",
            [nearby_address_id],
        )
        .unwrap();
        drop(conn);

        let markers = query_markers(
            &database,
            HamBounds {
                west: -123.0,
                south: 47.0,
                east: -122.0,
                north: 48.0,
            },
            14.0,
            &HamFilter::default(),
            false,
        )
        .unwrap();
        assert_eq!(
            markers.len(),
            2,
            "nearby licenses should remain separate below the cluster threshold"
        );
        let marker = markers
            .iter()
            .find(|marker| marker.representative_callsign == "K1NEW")
            .unwrap();
        assert_eq!(marker.representative_operator_class, "T");
        assert_eq!(marker.address_count, 1);
        assert_eq!(marker.location_count, 1);
        let license = marker.single.as_ref().unwrap();
        assert_eq!(license.callsign, "K1NEW");
        assert_eq!(license.first_seen_date.as_deref(), Some("2025-01-01"));

        let query = AdvancedSearchQuery {
            callsign: "k1n".to_string(),
            ..AdvancedSearchQuery::default()
        };
        let callsigns: Vec<_> = search_advanced(&database, &query, 50)
            .unwrap()
            .into_iter()
            .filter_map(|result| match result {
                SearchResult::Ham(ham) => Some(ham),
                _ => None,
            })
            .collect();
        assert_eq!(callsigns.len(), 1);
        assert_eq!(callsigns[0].callsign, "K1NEW");
        assert_eq!(callsigns[0].lat, Some(47.61));
        assert_eq!(
            callsigns[0]
                .as_geocoded_license()
                .expect("geocoded search result")
                .callsign,
            "K1NEW"
        );

        let mut conn = open_connection(&database).unwrap();
        let tx = conn.transaction().unwrap();
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO license
                     (uls_id, callsign, status, radio_service, first_seen_date,
                      operator_class, entity_name, address_id)
                     VALUES (?1, ?2, 'A', 'HA', '2025-01-01',
                             'T', 'DENSITY TEST', ?3)",
                )
                .unwrap();
            // Two licenses already exist; 499 more puts the viewport one over
            // the 500-license clustering threshold.
            for index in 0..499_i64 {
                insert
                    .execute(params![
                        10_000 + index,
                        format!("KTEST{index:03}"),
                        address_id
                    ])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
        drop(conn);

        let dense_markers = query_markers(
            &database,
            HamBounds {
                west: -123.0,
                south: 47.0,
                east: -122.0,
                north: 48.0,
            },
            14.0,
            &HamFilter::default(),
            false,
        )
        .unwrap();
        assert_eq!(dense_markers.len(), 1);
        assert_eq!(dense_markers[0].license_count, HAM_CLUSTER_THRESHOLD + 1);
        assert_eq!(dense_markers[0].location_count, 2);

        let stale_generation = Arc::new(AtomicU64::new(2));
        let canceled = query_markers_cancellable(
            &database,
            HamBounds {
                west: -123.0,
                south: 47.0,
                east: -122.0,
                north: 48.0,
            },
            14.0,
            &HamFilter::default(),
            false,
            stale_generation,
            1,
        );
        assert!(
            canceled.is_err(),
            "SQLite should interrupt a viewport query whose generation is already stale"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn clustering_starts_only_above_the_viewport_threshold() {
        assert!(!should_cluster_hams(HAM_CLUSTER_THRESHOLD));
        assert!(should_cluster_hams(HAM_CLUSTER_THRESHOLD + 1));
    }

    #[test]
    #[ignore = "large integration smoke test requiring a local FCC snapshot"]
    fn imports_local_fcc_snapshot() {
        let source = Path::new("amateur");
        if !source.join("HD.dat").is_file() {
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "ridgecast-amateur-full-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let database = root.join("amateur.sqlite");
        let metadata = import_directory(&database, source, |_, _| {}).unwrap();
        assert_eq!(metadata.license_count, 1_690_095);
        assert_eq!(metadata.active_count, 827_267);
        assert!(metadata.total_address_count > 700_000);
        let _ = std::fs::remove_dir_all(root);
    }
}
