//! Disk budget and least-recently-used eviction for downloaded geodata.
//!
//! Map tiles, terrain, and land cover accumulate on disk without bound: a few
//! weeks of coverage work can leave tens of gigabytes behind. This module lets
//! the user cap categories independently and enforces those caps by deleting
//! the least recently used files from that same category first.
//!
//! Concurrency ownership: enforcement runs on one background thread owned by
//! this module. Callers only set flags and read the last published usage
//! snapshot, so nothing here walks the cache on the UI thread. The one
//! local inventory is persisted and reconciled on that same worker. Download
//! admission uses shared in-memory byte totals and reservations, never a scan.
//!
//! Safety rules for eviction, in order of importance:
//! - Partially downloaded files (`.tmp`, written by `terrain::fetcher`) are
//!   never candidates and are not counted as cache usage.
//! - A file used or written within `IN_USE_GRACE_SECS` is treated as part of
//!   the active working set and is kept even when that leaves us over budget,
//!   mirroring the in-memory tile cache's grace period.
//! - A delete that fails is logged and skipped, never retried in a loop.
//!   Windows refuses to unlink a file another thread still has open, which is
//!   exactly the case we must not force.

mod admission;
mod directories;
mod eviction;
mod leases;
mod mutation;
mod policy;
mod service;
#[cfg(test)]
mod tests;

pub use admission::{
    InsufficientCapacity, StorageAdmissionError, admit_category_storage, reserve_storage,
};
pub use directories::{CacheDirectories, CacheUsage, CategoryUsage};
#[cfg(test)]
pub(crate) use leases::active_lease_count_under;
pub use leases::{CacheLease, active_lease_count, is_leased, pin, total_leased_bytes, unpin};
pub use mutation::land_cover_crop_generation;
pub(crate) use mutation::{land_cover_crop_epoch, land_cover_crop_revision, mutation_guard};
pub use policy::{
    CacheBudgets, CacheCategory, MAX_LIMIT_MB, MIN_LIMIT_MB, format_bytes, suggested_limit_mb,
};
pub(crate) use service::offline_tile_revisions;
#[cfg(test)]
pub(crate) use service::test_configuration;
pub use service::{
    budgets, clear_revision, configure, content_revision, is_busy, last_report, note_bytes_written,
    note_file_removed, note_file_written, request_clear, request_compaction, request_eviction,
    request_scan, set_budgets, touch, usage,
};

mod index;
pub use index::StorageReservation;
