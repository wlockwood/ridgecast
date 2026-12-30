//! Pinned directories and file leases that shield data from eviction.

use super::directories::CacheDirectories;
use super::mutation::{mutation_guard, mutation_lock};
use super::policy::CacheCategory;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

/// Directories held open by active work. Files under a pinned directory are
/// never eviction candidates, however old their timestamps are.
///
/// The 60-second use grace is not enough on its own: a scene built an hour ago
/// and handed to a `Detailed` solve is still in use, and deleting its meshes
/// mid-trace would fail the run rather than save space.
static PINNED_DIRECTORIES: LazyLock<Mutex<Vec<PathBuf>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// Protects `directory` and everything under it until [`unpin`] is called.
/// Repeated pins of the same directory nest; the last `unpin` releases it.
pub fn pin(directory: &Path) {
    PINNED_DIRECTORIES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(directory.to_path_buf());
}

pub fn unpin(directory: &Path) {
    let mut pinned = PINNED_DIRECTORIES
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(index) = pinned.iter().rposition(|entry| entry == directory) {
        pinned.remove(index);
    }
}

pub(super) fn pinned_snapshot() -> Vec<PathBuf> {
    PINNED_DIRECTORIES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

pub(super) fn is_pinned(path: &Path, pinned: &[PathBuf]) -> bool {
    pinned.iter().any(|directory| path.starts_with(directory))
}

/// Files actively leased by running pipelines or background tasks.
/// Leased files are protected from eviction at all times.
static ACTIVE_LEASES: LazyLock<Mutex<HashMap<PathBuf, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// An RAII lease that protects a cached file from eviction while in active use.
#[derive(Debug)]
pub struct CacheLease {
    path: PathBuf,
}

impl CacheLease {
    /// Protects `path` until the returned lease is dropped. Leases on one path count, so the
    /// file stays protected until the last is dropped. The file need not exist yet.
    pub fn acquire(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let _mutation = mutation_guard(&path);
        Self::acquire_guarded(path)
    }

    pub(crate) fn acquire_while(path: PathBuf, active: &impl Fn() -> bool) -> Option<Self> {
        let lock = mutation_lock(&path);
        loop {
            if !active() {
                return None;
            }
            match lock.try_lock() {
                Ok(_mutation) => return Some(Self::acquire_guarded(path)),
                Err(std::sync::TryLockError::Poisoned(error)) => {
                    let _mutation = error.into_inner();
                    return Some(Self::acquire_guarded(path));
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }

    fn acquire_guarded(path: PathBuf) -> Self {
        let mut leases = ACTIVE_LEASES.lock().unwrap_or_else(|e| e.into_inner());
        *leases.entry(path.clone()).or_insert(0) += 1;
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CacheLease {
    fn drop(&mut self) {
        let mut leases = ACTIVE_LEASES.lock().unwrap_or_else(|e| e.into_inner());
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            leases.entry(self.path.clone())
        {
            if *entry.get() <= 1 {
                entry.remove();
            } else {
                *entry.get_mut() -= 1;
            }
        }
    }
}

/// Whether a live `CacheLease` covers exactly `path` (leases do not cover directories).
pub fn is_leased(path: &Path) -> bool {
    let leases = ACTIVE_LEASES.lock().unwrap_or_else(|e| e.into_inner());
    leases.get(path).copied().unwrap_or(0) > 0
}

pub fn active_lease_count() -> usize {
    let leases = ACTIVE_LEASES.lock().unwrap_or_else(|e| e.into_inner());
    leases.values().sum()
}

#[cfg(test)]
pub(crate) fn active_lease_count_under(root: &Path) -> usize {
    // Other test workers hold real leases. Counting or clearing their entries
    // can both hide leaks and expose leased files to premature eviction.
    ACTIVE_LEASES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(path, _)| path.starts_with(root))
        .map(|(_, count)| count)
        .sum()
}

pub fn total_leased_bytes(category: CacheCategory, directories: &CacheDirectories) -> u64 {
    let leases = ACTIVE_LEASES.lock().unwrap_or_else(|e| e.into_inner());
    let mut total = 0u64;
    for path in leases.keys() {
        if directories.category_of(path) == Some(category)
            && let Ok(meta) = std::fs::metadata(path)
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}
