//! Local inventory and storage reservations. Only the maintenance worker persists/scans.

use super::{CacheCategory, CacheDirectories};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

const SNAPSHOT_NAME: &str = ".ridgecast-cache-index-v1.sqlite";
const MAX_SNAPSHOT_BYTES: u64 = 128 * 1024 * 1024;
const MAX_FILES: usize = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Entry {
    pub category: CacheCategory,
    pub bytes: u64,
}

#[derive(Default)]
pub(super) struct Ledger {
    files: HashMap<PathBuf, Entry>,
    totals: [u64; CacheCategory::COUNT],
    reserved: [u64; CacheCategory::COUNT],
    tickets: HashMap<u64, Ticket>,
    next_ticket: u64,
    changes: Option<HashMap<PathBuf, Option<Entry>>>,
    pub ready: bool,
    pub sweep: u64,
    pub eviction_requested: u64,
    pub eviction_completed: u64,
    pub pending: HashMap<PathBuf, Option<Entry>>,
    pub headroom: [u64; CacheCategory::COUNT],
}

struct Ticket {
    path: PathBuf,
    category: CacheCategory,
    bytes: u64,
    charge: u64,
}

impl Ledger {
    pub fn used(&self, category: CacheCategory) -> u64 {
        self.totals[category.index()]
    }

    pub fn claimed(&self, category: CacheCategory) -> u64 {
        self.used(category)
            .saturating_add(self.reserved[category.index()])
    }

    pub fn total_claimed(&self) -> u64 {
        self.totals
            .iter()
            .chain(&self.reserved)
            .copied()
            .fold(0, u64::saturating_add)
    }

    pub fn record(&mut self, path: PathBuf, category: CacheCategory, bytes: u64) {
        let entry = Entry { category, bytes };
        if let Some(old) = self.files.insert(path.clone(), entry) {
            self.totals[old.category.index()] =
                self.totals[old.category.index()].saturating_sub(old.bytes);
        }
        self.totals[category.index()] = self.totals[category.index()].saturating_add(bytes);
        self.reprice(&path);
        self.pending.insert(path.clone(), Some(entry));
        if let Some(changes) = &mut self.changes {
            changes.insert(path, Some(entry));
        }
    }

    pub fn remove(&mut self, path: &Path) {
        if let Some(old) = self.files.remove(path) {
            self.totals[old.category.index()] =
                self.totals[old.category.index()].saturating_sub(old.bytes);
        }
        self.reprice(path);
        self.pending.insert(path.to_path_buf(), None);
        if let Some(changes) = &mut self.changes {
            changes.insert(path.to_path_buf(), None);
        }
    }

    fn reprice(&mut self, path: &Path) {
        let stored = self.files.get(path).map_or(0, |entry| entry.bytes);
        for ticket in self
            .tickets
            .values_mut()
            .filter(|ticket| ticket.path == path)
        {
            let charged = ticket.bytes.saturating_sub(stored);
            self.reserved[ticket.category.index()] = self.reserved[ticket.category.index()]
                .saturating_sub(ticket.charge)
                .saturating_add(charged);
            ticket.charge = charged;
        }
    }

    pub fn reserved(&self, category: CacheCategory) -> u64 {
        self.reserved[category.index()]
    }

    pub fn additional(&self, path: &Path, bytes: u64) -> u64 {
        bytes.saturating_sub(self.files.get(path).map_or(0, |entry| entry.bytes))
    }

    pub fn reserve(
        &mut self,
        path: PathBuf,
        category: CacheCategory,
        bytes: u64,
        limit: Option<u64>,
    ) -> Option<u64> {
        let additional = self.additional(&path, bytes);
        if limit.is_some_and(|limit| self.claimed(category).saturating_add(additional) > limit) {
            return None;
        }
        self.next_ticket = self.next_ticket.wrapping_add(1);
        let ticket = self.next_ticket;
        self.tickets.insert(
            ticket,
            Ticket {
                path,
                category,
                bytes,
                charge: additional,
            },
        );
        self.reserved[category.index()] =
            self.reserved[category.index()].saturating_add(additional);
        Some(ticket)
    }

    pub fn release(&mut self, ticket: u64) {
        if let Some(ticket) = self.tickets.remove(&ticket) {
            self.reserved[ticket.category.index()] =
                self.reserved[ticket.category.index()].saturating_sub(ticket.charge);
        }
    }

    pub fn begin_scan(&mut self) {
        // Also collect startup writes while a snapshot is loading.
        self.changes.get_or_insert_with(HashMap::new);
    }

    /// Build the large map without the admission mutex.
    pub fn prepare(files: Vec<(PathBuf, Entry)>) -> Self {
        let mut ledger = Self::default();
        for (path, entry) in files {
            if let Some(old) = ledger.files.insert(path, entry) {
                ledger.totals[old.category.index()] =
                    ledger.totals[old.category.index()].saturating_sub(old.bytes);
            }
            ledger.totals[entry.category.index()] =
                ledger.totals[entry.category.index()].saturating_add(entry.bytes);
        }
        ledger.ready = true;
        ledger
    }

    /// Short publication: overlay concurrent mutations and swap ownership. The
    /// caller drops the retired map AFTER releasing the admission mutex.
    pub fn replace_scan(&mut self, prepared: Self) -> Self {
        let mut retired = std::mem::replace(self, prepared);
        let changes = retired.changes.take().unwrap_or_default();
        for (path, entry) in changes {
            match entry {
                Some(entry) => self.record(path, entry.category, entry.bytes),
                None => self.remove(&path),
            }
        }
        self.tickets = std::mem::take(&mut retired.tickets);
        self.next_ticket = retired.next_ticket;
        for ticket in self.tickets.values_mut() {
            ticket.charge = ticket
                .bytes
                .saturating_sub(self.files.get(&ticket.path).map_or(0, |entry| entry.bytes));
            self.reserved[ticket.category.index()] =
                self.reserved[ticket.category.index()].saturating_add(ticket.charge);
        }
        self.sweep = retired.sweep.wrapping_add(1);
        self.eviction_requested = retired.eviction_requested;
        self.eviction_completed = retired.eviction_completed;
        self.headroom = retired.headroom;
        retired
    }

    #[cfg(test)]
    pub fn finish_scan(&mut self, files: Vec<(PathBuf, Entry)>) {
        drop(self.replace_scan(Self::prepare(files)));
    }
}

pub(super) struct FileIndex {
    pub directories: CacheDirectories,
    pub ledger: Mutex<Ledger>,
    pub changed: Condvar,
}

impl Default for FileIndex {
    fn default() -> Self {
        Self::new(CacheDirectories::default())
    }
}

impl FileIndex {
    pub fn new(directories: CacheDirectories) -> Self {
        let mut ledger = Ledger {
            ready: directories.is_empty(),
            ..Ledger::default()
        };
        ledger.begin_scan();
        Self {
            directories,
            ledger: Mutex::new(ledger),
            changed: Condvar::new(),
        }
    }

    pub fn record(&self, path: &Path, bytes: u64) {
        if self.directories.distinct_roots().iter().any(|root| {
            path.strip_prefix(root).is_ok_and(|relative| {
                relative
                    .components()
                    .any(|part| super::service::is_temporary(Path::new(part.as_os_str())))
            })
        }) {
            return;
        }
        if let Some(category) = self.directories.category_of(path) {
            self.ledger
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record(path.to_path_buf(), category, bytes);
            super::service::advance_generation(category);
            self.changed.notify_all();
        }
    }

    pub fn remove(&self, path: &Path) {
        let Some(category) = self.directories.category_of(path) else {
            return;
        };
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path);
        super::service::advance_generation(category);
        self.changed.notify_all();
    }
}

/// A failed write or canceled job releases its reservation automatically.
pub struct StorageReservation {
    pub(super) index: std::sync::Arc<FileIndex>,
    pub(super) ticket: u64,
    pub(super) _lease: super::CacheLease,
}

impl Drop for StorageReservation {
    fn drop(&mut self) {
        self.index
            .ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .release(self.ticket);
        self.index.changed.notify_all();
    }
}

pub(super) struct Snapshot {
    roots: [Vec<PathBuf>; CacheCategory::COUNT],
    files: Vec<(PathBuf, Entry)>,
}

impl Snapshot {
    #[cfg(test)]
    pub fn new(directories: &CacheDirectories, ledger: &Ledger) -> Self {
        Self::from_files(
            directories,
            ledger.files.iter().map(|(p, e)| (p.clone(), *e)).collect(),
        )
    }

    pub fn from_files(directories: &CacheDirectories, files: Vec<(PathBuf, Entry)>) -> Self {
        Self {
            roots: directories.roots.clone(),
            files,
        }
    }

    pub fn load(directories: &CacheDirectories) -> Option<Self> {
        let path = snapshot_path(directories)?;
        if std::fs::metadata(&path).ok()?.len() > MAX_SNAPSHOT_BYTES {
            return None;
        }
        let connection =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .ok()?;
        let layout: String = connection
            .query_row(
                "SELECT layout FROM inventory_meta WHERE version=1",
                [],
                |row| row.get(0),
            )
            .ok()?;
        if serde_json::from_str::<[Vec<PathBuf>; CacheCategory::COUNT]>(&layout).ok()?
            != directories.roots
        {
            return None;
        }
        let mut statement = connection
            .prepare("SELECT path, entry FROM inventory_files LIMIT 1000001")
            .ok()?;
        let mut rows = statement.query([]).ok()?;
        let mut files = Vec::new();
        while let Some(row) = rows.next().ok()? {
            if files.len() >= MAX_FILES {
                return None;
            }
            let path: String = row.get(0).ok()?;
            let entry: String = row.get(1).ok()?;
            if path.len() > 16 * 1024 || entry.len() > 1024 {
                return None;
            }
            let path: PathBuf = serde_json::from_str(&path).ok()?;
            let entry: Entry = serde_json::from_str(&entry).ok()?;
            if directories.category_of(&path) != Some(entry.category)
                || path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return None;
            }
            files.push((path, entry));
        }
        Some(Self {
            roots: directories.roots.clone(),
            files,
        })
    }

    #[cfg(test)]
    pub fn save(&self) -> std::io::Result<()> {
        self.save_with_updates(&HashMap::new())
    }

    pub fn save_with_updates(
        &self,
        updates: &HashMap<PathBuf, Option<Entry>>,
    ) -> std::io::Result<()> {
        let directories = CacheDirectories {
            roots: self.roots.clone(),
        };
        let Some(mut connection) = open_database(&directories)? else {
            return Ok(());
        };
        let transaction = connection.transaction().map_err(std::io::Error::other)?;
        transaction
            .execute("DELETE FROM inventory_files", [])
            .map_err(std::io::Error::other)?;
        transaction
            .execute("DELETE FROM inventory_meta", [])
            .map_err(std::io::Error::other)?;
        transaction
            .execute(
                "INSERT INTO inventory_meta(version,layout) VALUES(1,?1)",
                [serde_json::to_string(&self.roots)?],
            )
            .map_err(std::io::Error::other)?;
        {
            let mut insert = transaction
                .prepare("INSERT OR REPLACE INTO inventory_files(path,entry) VALUES(?1,?2)")
                .map_err(std::io::Error::other)?;
            for (path, entry) in &self.files {
                insert
                    .execute(rusqlite::params![
                        serde_json::to_string(path)?,
                        serde_json::to_string(entry)?
                    ])
                    .map_err(std::io::Error::other)?;
            }
        }
        apply_updates(&transaction, updates)?;
        transaction.commit().map_err(std::io::Error::other)
    }

    pub fn update(
        directories: &CacheDirectories,
        updates: &HashMap<PathBuf, Option<Entry>>,
    ) -> std::io::Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let Some(mut connection) = open_database(directories)? else {
            return Ok(());
        };
        let layout: String = connection
            .query_row(
                "SELECT layout FROM inventory_meta WHERE version=1",
                [],
                |row| row.get(0),
            )
            .map_err(std::io::Error::other)?;
        if layout != serde_json::to_string(&directories.roots)? {
            return Err(std::io::Error::other("inventory layout changed"));
        }
        let transaction = connection.transaction().map_err(std::io::Error::other)?;
        apply_updates(&transaction, updates)?;
        transaction.commit().map_err(std::io::Error::other)
    }

    pub fn into_files(self) -> Vec<(PathBuf, Entry)> {
        self.files
    }
}

fn open_database(directories: &CacheDirectories) -> std::io::Result<Option<rusqlite::Connection>> {
    let Some(path) = snapshot_path(directories) else {
        return Ok(None);
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let connection = rusqlite::Connection::open(&path).map_err(std::io::Error::other)?;
    connection
        .busy_timeout(std::time::Duration::from_millis(250))
        .map_err(std::io::Error::other)?;
    let schema = "CREATE TABLE IF NOT EXISTS inventory_meta(version INTEGER PRIMARY KEY,layout TEXT NOT NULL); CREATE TABLE IF NOT EXISTS inventory_files(path TEXT PRIMARY KEY,entry TEXT NOT NULL);";
    if let Err(error) = connection.execute_batch(schema) {
        let corrupt = matches!(&error, rusqlite::Error::SqliteFailure(code, _) if matches!(code.code, rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase));
        if !corrupt {
            return Err(std::io::Error::other(error));
        }
        drop(connection);
        // This file is disposable inventory metadata, never a source tile.
        std::fs::remove_file(&path)?;
        let replacement = rusqlite::Connection::open(path).map_err(std::io::Error::other)?;
        replacement
            .execute_batch(schema)
            .map_err(std::io::Error::other)?;
        return Ok(Some(replacement));
    }
    Ok(Some(connection))
}

fn apply_updates(
    transaction: &rusqlite::Transaction<'_>,
    updates: &HashMap<PathBuf, Option<Entry>>,
) -> std::io::Result<()> {
    let mut insert = transaction
        .prepare("INSERT OR REPLACE INTO inventory_files(path,entry) VALUES(?1,?2)")
        .map_err(std::io::Error::other)?;
    let mut remove = transaction
        .prepare("DELETE FROM inventory_files WHERE path=?1")
        .map_err(std::io::Error::other)?;
    for (path, entry) in updates {
        let path = serde_json::to_string(path)?;
        if let Some(entry) = entry {
            insert
                .execute(rusqlite::params![path, serde_json::to_string(entry)?])
                .map_err(std::io::Error::other)?;
        } else {
            remove.execute([path]).map_err(std::io::Error::other)?;
        }
    }
    Ok(())
}

pub(super) fn snapshot_path(directories: &CacheDirectories) -> Option<PathBuf> {
    Some(
        directories
            .of(CacheCategory::PointClouds)
            .first()?
            .parent()?
            .join(SNAPSHOT_NAME),
    )
}

pub(super) fn is_snapshot(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(SNAPSHOT_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::disk_cache::CacheCategory;

    const POINTS: CacheCategory = CacheCategory::PointClouds;

    #[test]
    fn offline_cold_replay_population_replacement_and_eviction_advance_generation() {
        let _scope = crate::engine::download_tracker::TestOfflineScope::new();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let population = root.join("population");
        let index = FileIndex::new(CacheDirectories::from_roots(
            &root.join("maps"),
            &root.join("terrain"),
            &root.join("cover"),
            &population,
            &root.join("lidar"),
        ));
        let path = population.join("country.tif");
        let generation = || crate::engine::disk_cache::content_revision(CacheCategory::Population);
        index.record(&path, 42);
        let initial = generation();
        index.record(&path, 42);
        let replaced = generation();
        assert!(replaced > initial);
        index.remove(&path);
        assert!(generation() > replaced);
    }

    #[test]
    fn repeated_snapshot_paths_are_counted_once() {
        let ledger = Ledger::prepare(vec![
            (
                "tile".into(),
                Entry {
                    category: POINTS,
                    bytes: 60,
                },
            ),
            (
                "tile".into(),
                Entry {
                    category: POINTS,
                    bytes: 80,
                },
            ),
        ]);
        assert_eq!(ledger.used(POINTS), 80);
        assert_eq!(ledger.files.len(), 1);
    }

    #[test]
    fn concurrent_reservations_cannot_claim_the_same_remaining_space() {
        let mut ledger = Ledger::default();
        ledger.record("a".into(), POINTS, 60);
        let first = ledger.reserve("b".into(), POINTS, 30, Some(100)).unwrap();
        assert!(ledger.reserve("c".into(), POINTS, 30, Some(100)).is_none());
        ledger.release(first);
        assert!(ledger.reserve("c".into(), POINTS, 30, Some(100)).is_some());
    }

    #[test]
    fn replacing_and_removing_files_adjusts_totals_without_double_counting() {
        let mut ledger = Ledger::default();
        ledger.record("a".into(), POINTS, 60);
        let ticket = ledger.reserve("a".into(), POINTS, 80, Some(100)).unwrap();
        ledger.record("a".into(), POINTS, 80);
        ledger.release(ticket);
        assert_eq!(ledger.used(POINTS), 80);
        ledger.remove(&PathBuf::from("a"));
        assert_eq!(ledger.used(POINTS), 0);
    }

    #[test]
    fn removing_a_replacement_baseline_keeps_the_full_inflight_write_reserved() {
        let mut ledger = Ledger::default();
        ledger.record("a".into(), POINTS, 60);
        let ticket = ledger.reserve("a".into(), POINTS, 80, Some(100)).unwrap();
        ledger.remove(&PathBuf::from("a"));
        assert!(ledger.reserve("b".into(), POINTS, 80, Some(100)).is_none());
        ledger.record("a".into(), POINTS, 80);
        ledger.release(ticket);
        assert_eq!(ledger.claimed(POINTS), 80);
    }

    #[test]
    fn ordinary_reconciliation_does_not_complete_a_requested_eviction() {
        let mut ledger = Ledger {
            eviction_requested: 2,
            eviction_completed: 1,
            ..Ledger::default()
        };
        ledger.begin_scan();
        ledger.finish_scan(Vec::new());
        assert_eq!(ledger.eviction_completed, 1);
    }

    #[test]
    fn reconciliation_preserves_writes_and_deletions_during_the_scan() {
        let mut ledger = Ledger::default();
        ledger.record("old".into(), POINTS, 60);
        ledger.begin_scan();
        ledger.record("new".into(), POINTS, 25);
        ledger.remove(&PathBuf::from("old"));
        ledger.finish_scan(vec![(
            "old".into(),
            Entry {
                category: POINTS,
                bytes: 60,
            },
        )]);
        assert_eq!(ledger.used(POINTS), 25);
        assert!(!ledger.files.contains_key(&PathBuf::from("old")));
    }

    #[test]
    fn persistent_inventory_round_trips_and_rejects_another_layout() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let directories = CacheDirectories::from_roots(
            root,
            root,
            &root.join("landcover"),
            &root.join("population"),
            &root.join("lidar"),
        );
        let tile = root.join("lidar/tiles/dataset/0-0-0-0.laz");
        let mut ledger = Ledger::default();
        ledger.record(tile.clone(), POINTS, 12);
        let snapshot = Snapshot::new(&directories, &ledger);
        snapshot.save().unwrap();
        let restored = Snapshot::load(&directories).unwrap();
        assert_eq!(
            restored.files,
            vec![(
                tile,
                Entry {
                    category: POINTS,
                    bytes: 12
                }
            )]
        );
        let foreign = CacheDirectories::from_roots(root, root, root, root, &root.join("different"));
        assert!(Snapshot::load(&foreign).is_none());
        std::fs::write(snapshot_path(&directories).unwrap(), b"{broken").unwrap();
        assert!(Snapshot::load(&directories).is_none());
        snapshot.save().unwrap();
        assert!(Snapshot::load(&directories).is_some());
    }

    #[test]
    fn incremental_persistence_preserves_other_files_and_applies_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let directories = CacheDirectories::from_roots(
            root,
            root,
            &root.join("landcover"),
            &root.join("population"),
            &root.join("lidar"),
        );
        let a = root.join("lidar/tiles/a.laz");
        let b = root.join("lidar/tiles/b.laz");
        let mut ledger = Ledger::default();
        ledger.record(a.clone(), POINTS, 10);
        ledger.record(b.clone(), POINTS, 20);
        Snapshot::new(&directories, &ledger).save().unwrap();
        Snapshot::update(
            &directories,
            &HashMap::from([
                (a, None),
                (
                    b.clone(),
                    Some(Entry {
                        category: POINTS,
                        bytes: 30,
                    }),
                ),
            ]),
        )
        .unwrap();
        assert_eq!(
            Snapshot::load(&directories).unwrap().files,
            [(
                b,
                Entry {
                    category: POINTS,
                    bytes: 30
                }
            )]
        );
    }
}
