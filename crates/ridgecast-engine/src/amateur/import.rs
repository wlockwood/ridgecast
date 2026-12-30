//! FCC archive download and the HD/AM/HS/EN importers.

use super::FCC_AMATEUR_URL;
use super::address::normalize_address;
use super::models::HamCatalogMetadata;
use super::schema::{
    initialize_database, load_metadata, open_connection, set_metadata_tx, unix_now,
};
use crate::engine::download_tracker;
use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, Transaction, params};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

// National tables can span gigabytes. Bound total work and the per-record
// allocation separately so a missing newline cannot buffer the whole stream.
const MAX_FCC_ZIP: u64 = 2 * 1024 * 1024 * 1024;
const MAX_TABLE: u64 = 4 * 1024 * 1024 * 1024;
const MAX_ROW: u64 = 64 * 1024;

struct Table<R> {
    reader: std::io::Take<R>,
}

impl<R: Read> Read for Table<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.reader.read(buf)?;
        if self.reader.limit() == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "oversized FCC table",
            ));
        }
        Ok(n)
    }
}

fn table<R: Read>(input: R) -> BufReader<Table<R>> {
    BufReader::new(Table {
        reader: input.take(MAX_TABLE + 1),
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
        import_hd(&tx, table(File::open(hd)?), &mut progress)?;
        import_am(&tx, table(File::open(am)?), &mut progress)?;
        import_hs(&tx, table(File::open(hs)?), &mut progress)?;
        import_en(&tx, table(File::open(en)?), &mut progress)?;
        tx.commit()?;
    }

    let source_created = File::open(source_dir.join("counts"))
        .and_then(|file| {
            let mut s = String::new();
            file.take(MAX_ROW).read_to_string(&mut s)?;
            Ok(s)
        })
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
    let mut archive =
        crate::archive::open(file, MAX_FCC_ZIP, 256).context("reading FCC ZIP archive")?;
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
            import_hd(&tx, table(entry), &mut progress)?;
        }
        {
            let entry = archive
                .by_name("AM.dat")
                .context("AM.dat missing from FCC archive")?;
            import_am(&tx, table(entry), &mut progress)?;
        }
        {
            let entry = archive
                .by_name("HS.dat")
                .context("HS.dat missing from FCC archive")?;
            import_hs(&tx, table(entry), &mut progress)?;
        }
        {
            let entry = archive
                .by_name("EN.dat")
                .context("EN.dat missing from FCC archive")?;
            import_en(&tx, table(entry), &mut progress)?;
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
pub(super) const MAX_ARCHIVE_TEXT_BYTES: u64 = 256 * 1024 * 1024;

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
    if response
        .content_length()
        .is_some_and(|bytes| bytes > MAX_FCC_ZIP)
    {
        return Err(anyhow!("FCC archive exceeds 2 GiB"));
    }
    let total = response
        .content_length()
        .and_then(|bytes| usize::try_from(bytes).ok());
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
        let mut output = tempfile::NamedTempFile::new_in(cache_dir)?;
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
            if downloaded as u64 + read as u64 > MAX_FCC_ZIP {
                return Err(anyhow!("FCC archive exceeds 2 GiB"));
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
        // A short response or a successful HTTP error page must leave a prior download intact.
        let mut archive = crate::archive::open(output.reopen()?, MAX_FCC_ZIP, 256)?;
        for name in ["HD.dat", "AM.dat", "HS.dat", "EN.dat"] {
            if archive.by_name(name)?.size() > MAX_TABLE {
                return Err(anyhow!("oversized FCC table"));
            }
        }
        drop(archive);
        if !download_tracker::checkpoint(ticket) {
            return Err(anyhow!("FCC database download canceled"));
        }
        output.persist(&destination)?;
        Ok(())
    })();

    match result {
        Ok(()) => {
            download_tracker::unregister_download(&download_id);
            Ok(destination)
        }
        Err(error) => {
            download_tracker::mark_download_failed_with_detail(&download_id, error.to_string());
            Err(error)
        }
    }
}

/// Converts the FCC's `MM/DD/YYYY` to `YYYY-MM-DD` (sortable as text, which the SQL date
/// comparisons rely on). `None` for blank or malformed input.
pub(super) fn normalize_fcc_date(value: &str) -> Option<String> {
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
    let size = reader.take(MAX_ROW + 1).read_until(b'\n', buffer)?;
    if size as u64 > MAX_ROW {
        return Err(anyhow!("FCC row exceeds 64 KiB"));
    }
    Ok(size > 0)
}

/// Finds the "File Creation Date:" line in the FCC `counts` file.
fn parse_counts_created_at(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.strip_prefix("File Creation Date:"))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod limits {
    use super::*;
    #[test]
    fn fcc_rows_and_table_streams_stop_at_independent_limits() {
        let input = vec![b'X'; MAX_ROW as usize * 2];
        let mut row = Vec::new();
        assert!(read_lossy_line(&mut input.as_slice(), &mut row).is_err());
        assert_eq!(row.len(), MAX_ROW as usize + 1);
        let mut capped = Table {
            reader: input.as_slice().take(4),
        };
        assert!(capped.read_to_end(&mut Vec::new()).is_err());
        assert!(read_lossy_line(&mut b"OK\n".as_slice(), &mut row).unwrap());
        assert_eq!(row, b"OK\n");
    }
}
