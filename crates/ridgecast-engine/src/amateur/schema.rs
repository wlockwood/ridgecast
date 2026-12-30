//! Catalog database location, connection, schema and metadata.

use super::models::HamCatalogMetadata;
use anyhow::{Context, Result};
use directories::ProjectDirs;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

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
pub(super) fn open_connection(path: &Path) -> Result<Connection> {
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
         CREATE INDEX IF NOT EXISTS address_zip_idx ON address(zip);
         CREATE TABLE IF NOT EXISTS county_boundary (
             geoid TEXT PRIMARY KEY,
             name TEXT NOT NULL,
             basename TEXT NOT NULL,
             state_fips TEXT NOT NULL,
             state_code TEXT NOT NULL,
             state_name TEXT NOT NULL,
             center_lat REAL NOT NULL,
             center_lon REAL NOT NULL,
             min_lon REAL NOT NULL,
             max_lon REAL NOT NULL,
             min_lat REAL NOT NULL,
             max_lat REAL NOT NULL,
             rings_json TEXT NOT NULL,
             fetched_at_unix INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS county_boundary_basename_idx
             ON county_boundary(basename COLLATE NOCASE, state_fips);",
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

pub(super) fn set_metadata_tx(tx: &Transaction<'_>, key: &str, value: &str) -> Result<()> {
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

pub(super) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
