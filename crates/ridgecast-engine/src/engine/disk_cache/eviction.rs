//! Cache scans and the LRU eviction, compaction and clearing passes.

use super::directories::{CacheDirectories, CacheUsage, CategoryUsage};
use super::index;
use super::leases::{is_leased, is_pinned, pinned_snapshot};
use super::mutation::mutation_guard;
use super::policy::{BYTES_PER_MB, CacheBudgets, CacheCategory, format_bytes};
use super::service::{
    RECENT_USE, forget_recent_use, is_temporary, note_file_removed, note_file_written, now_secs,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A file used or written this recently counts as in use and is never evicted,
/// even when keeping it leaves the cache over budget. Matches the intent of
/// `terrain::fetcher::EVICTION_GRACE_SECS` one level down.
pub(super) const IN_USE_GRACE_SECS: u64 = 60;

/// One cached file, as seen by a sweep.
pub(super) struct CachedFile {
    pub(super) path: PathBuf,
    pub(super) category: CacheCategory,
    pub(super) bytes: u64,
    /// Newest of: this session's recorded use, the file's access time, its
    /// modification time.
    pub(super) last_used_secs: u64,
    pub(super) modified: Option<SystemTime>,
    /// In the active working set, so never a deletion candidate.
    pub(super) protected: bool,
}

pub(super) fn scan(directories: &CacheDirectories, now: u64) -> (Vec<CachedFile>, CategoryUsage) {
    let recent_use: HashMap<PathBuf, u64> = {
        let recent = RECENT_USE.lock().unwrap();
        recent
            .iter()
            .map(|(path, stamp)| (path.clone(), *stamp))
            .collect()
    };

    let pinned = pinned_snapshot();
    let mut files = Vec::new();
    let mut unclaimed = CategoryUsage::default();
    for root in directories.distinct_roots() {
        collect_files(
            &root,
            directories,
            now,
            &recent_use,
            &pinned,
            &mut files,
            &mut unclaimed,
        );
    }
    (files, unclaimed)
}

/// Iterative directory walk of `root`. Skips symlinks and `.tmp` files and silently ignores
/// unreadable directories, so a scan never fails; it just under-counts.
fn collect_files(
    root: &Path,
    directories: &CacheDirectories,
    now: u64,
    recent_use: &HashMap<PathBuf, u64>,
    pinned: &[PathBuf],
    out: &mut Vec<CachedFile>,
    unclaimed: &mut CategoryUsage,
) {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            // Never follow a link: it could point anywhere outside the cache.
            if file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            if file_type.is_dir() {
                if !is_temporary(&path) {
                    pending.push(path);
                }
                continue;
            }
            if !file_type.is_file() || is_temporary(&path) || index::is_snapshot(&path) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let Some(category) = directories.category_of(&path) else {
                unclaimed.bytes += metadata.len();
                unclaimed.files += 1;
                continue;
            };
            let last_used_secs = last_used_secs(&path, &metadata, recent_use, now);
            out.push(CachedFile {
                protected: now.saturating_sub(last_used_secs) < IN_USE_GRACE_SECS
                    || is_pinned(&path, pinned)
                    || is_leased(&path),
                path,
                category,
                bytes: metadata.len(),
                last_used_secs,
                modified: metadata.modified().ok(),
            });
        }
    }
}

pub(super) fn last_used_secs(
    path: &Path,
    metadata: &std::fs::Metadata,
    recent_use: &HashMap<PathBuf, u64>,
    now: u64,
) -> u64 {
    let unix_secs = |time: std::io::Result<SystemTime>| {
        time.ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|since_epoch| since_epoch.as_secs())
            .unwrap_or(0)
    };
    let stamp = recent_use
        .get(path)
        .copied()
        .unwrap_or(0)
        .max(unix_secs(metadata.accessed()))
        .max(unix_secs(metadata.modified()));
    // A filesystem that reports neither timestamp leaves nothing to rank by.
    // Treat the file as just used rather than delete at random.
    if stamp == 0 { now } else { stamp }
}

/// Tallies for one job. Compaction reuses the fields: "removed" counts files rewritten and
/// bytes saved.
#[derive(Default)]
pub(super) struct EvictionOutcome {
    pub(super) removed_files: usize,
    pub(super) removed_bytes: u64,
    /// Kept despite being over budget: in use, or undeletable right now.
    pub(super) skipped_files: usize,
}

impl EvictionOutcome {
    pub(super) fn report(&self) -> String {
        let mut report = if self.removed_files == 0 {
            "Nothing to remove.".to_string()
        } else {
            format!(
                "Removed {} file(s), freeing {}.",
                self.removed_files,
                format_bytes(self.removed_bytes)
            )
        };
        if self.skipped_files > 0 {
            report.push_str(&format!(
                " {} file(s) in use were kept.",
                self.skipped_files
            ));
        }
        report
    }

    /// The same counters, worded for a pass that rewrites rather than deletes.
    pub(super) fn compaction_report(&self) -> String {
        let mut report = if self.removed_files == 0 {
            "Already compact.".to_string()
        } else {
            format!(
                "Compressed {} file(s), reclaiming {}.",
                self.removed_files,
                format_bytes(self.removed_bytes)
            )
        };
        if self.skipped_files > 0 {
            report.push_str(&format!(
                " {} file(s) in use were left as they were.",
                self.skipped_files
            ));
        }
        report
    }
}

/// Rewrites cached rasters compressed, in place.
///
/// Terrain tiles and LiDAR surface rasters are compacted. Map tiles are PNG and
/// JPEG, point clouds are LAZ, and land cover is a palette image -- all already
/// entropy coded, so wrapping them spends CPU to save nothing (measured at
/// 99.9% for LAZ).
///
/// A file in the active working set is skipped rather than rewritten: the
/// rename underneath a reader would be a decode failure, and the file will
/// still be here for the next run.
pub(super) fn compact_files(files: &mut [CachedFile]) -> EvictionOutcome {
    let mut outcome = EvictionOutcome::default();
    for file in files.iter_mut() {
        if !is_compactable(file) {
            continue;
        }
        let _mutation = mutation_guard(&file.path);
        let replaced = std::fs::metadata(&file.path).is_ok_and(|metadata| {
            metadata.len() != file.bytes || metadata.modified().ok() != file.modified
        });
        if file.protected || replaced || is_leased(&file.path) {
            outcome.skipped_files += 1;
            continue;
        }
        match crate::engine::terrain::blob::compact(&file.path) {
            Ok(0) => {}
            Ok(saved) => {
                outcome.removed_bytes += saved;
                outcome.removed_files += 1;
                file.bytes = file.bytes.saturating_sub(saved);
                file.modified = std::fs::metadata(&file.path)
                    .ok()
                    .and_then(|m| m.modified().ok());
                note_file_written(&file.path, file.bytes);
            }
            Err(err) => {
                eprintln!(
                    "[GeodataCache] Could not compact {}: {err}",
                    file.path.display()
                );
                outcome.skipped_files += 1;
            }
        }
    }
    outcome
}

/// Whether a cached file is one of the raw rasters worth wrapping.
///
/// The LiDAR surface store holds `.tif` rasters alongside `surface.json`
/// manifests, and the catalog store is JSON throughout. Both are read with
/// plain `fs::read` and `serde_json`, not through the blob reader, so
/// compressing them would make them unparseable. Extension is the only thing
/// that separates them, and it is checked rather than assumed.
pub(super) fn is_compactable(file: &CachedFile) -> bool {
    match file.category {
        CacheCategory::Terrain => true,
        CacheCategory::LidarSurfaces => file
            .path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("tif")),
        _ => false,
    }
}

/// Trims each capped category to its cap, oldest use first. Population is skipped outright
/// even if a cap is somehow set, since re-fetching those rasters is costly.
pub(super) fn enforce_budgets(
    files: &mut Vec<CachedFile>,
    budgets: CacheBudgets,
) -> EvictionOutcome {
    let mut outcome = EvictionOutcome::default();
    // Least recently used first within every individual category.
    files.sort_by_key(|file| file.last_used_secs);

    for category in CacheCategory::ALL {
        if category == CacheCategory::Population {
            continue;
        }
        if let Some(limit_mb) = budgets.category_limit_mb(category) {
            trim(
                files,
                limit_mb * BYTES_PER_MB,
                |file| file.category == category,
                &mut outcome,
            );
        }
    }
    outcome
}

pub(super) fn clear_categories(
    files: &mut Vec<CachedFile>,
    categories: [bool; CacheCategory::COUNT],
) -> EvictionOutcome {
    let mut outcome = EvictionOutcome::default();
    files.sort_by_key(|file| file.last_used_secs);
    trim(
        files,
        0,
        |file| categories[file.category.index()],
        &mut outcome,
    );
    outcome
}

/// Deletes selected files, least recently used first, until they fit
/// `limit_bytes`. Survivors stay in `files` so a later pass sees the real
/// remaining usage.
pub(super) fn trim(
    files: &mut Vec<CachedFile>,
    limit_bytes: u64,
    selected: impl Fn(&CachedFile) -> bool,
    outcome: &mut EvictionOutcome,
) {
    let mut used: u64 = files
        .iter()
        .filter(|file| selected(file))
        .map(|file| file.bytes)
        .sum();
    if used <= limit_bytes {
        return;
    }

    // Taken once per pass (it locks and clones the pin list), after the scan and
    // just before the first delete.
    let pinned = pinned_snapshot();
    let mut kept = Vec::with_capacity(files.len());
    for file in std::mem::take(files) {
        if used <= limit_bytes || !selected(&file) {
            kept.push(file);
            continue;
        }
        let _mutation = mutation_guard(&file.path);
        let recently_used = RECENT_USE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peek(&file.path)
            .is_some_and(|stamp| now_secs().saturating_sub(*stamp) < IN_USE_GRACE_SECS);
        let replaced = std::fs::metadata(&file.path).is_ok_and(|metadata| {
            metadata.len() != file.bytes || metadata.modified().ok() != file.modified
        });
        if recently_used || replaced {
            outcome.skipped_files += 1;
            kept.push(file);
            continue;
        }
        // Re-checked under the same guard as lease acquisition and publication.
        if file.protected || is_leased(&file.path) || is_pinned(&file.path, &pinned) {
            outcome.skipped_files += 1;
            kept.push(file);
            continue;
        }
        match std::fs::remove_file(&file.path) {
            Ok(()) => {
                used = used.saturating_sub(file.bytes);
                outcome.removed_files += 1;
                outcome.removed_bytes += file.bytes;
                forget_recent_use(&file.path);
                note_file_removed(&file.path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                used = used.saturating_sub(file.bytes);
                note_file_removed(&file.path);
            }
            Err(err) => {
                // Windows refuses to unlink a file another thread has open,
                // which is precisely the file we must not delete.
                eprintln!(
                    "[GeodataCache] Keeping {} (could not remove it: {err})",
                    file.path.display()
                );
                outcome.skipped_files += 1;
                kept.push(file);
            }
        }
    }
    *files = kept;
}

pub(super) fn summarize(files: &[CachedFile], now: u64) -> CacheUsage {
    let mut usage = CacheUsage {
        measured_at_secs: now,
        ..CacheUsage::default()
    };
    for file in files {
        let category = &mut usage.categories[file.category.index()];
        category.bytes += file.bytes;
        category.files += 1;
    }
    usage
}
