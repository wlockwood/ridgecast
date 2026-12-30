//! Storage reservations and capacity admission for new downloads.

use super::index;
use super::index::StorageReservation;
use super::leases::CacheLease;
use super::policy::{BYTES_PER_MB, CacheCategory};
use super::service::{SERVICE, local_index, request_eviction};
use std::path::Path;
use std::time::Duration;

/// Storage wait outcomes are separate from network failures and must not be retried
/// against another provider.
#[derive(Debug)]
pub enum StorageAdmissionError {
    Canceled,
    Capacity(InsufficientCapacity),
}

pub(super) struct StorageHeadroom {
    pub(super) inventory: std::sync::Arc<index::FileIndex>,
    pub(super) category: CacheCategory,
    pub(super) bytes: u64,
}

impl Drop for StorageHeadroom {
    fn drop(&mut self) {
        let mut ledger = self
            .inventory
            .ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let headroom = &mut ledger.headroom[self.category.index()];
        *headroom = headroom.saturating_sub(self.bytes);
    }
}

/// Reserve shared capacity until a write completes or is abandoned. The common path
/// performs hash lookups and arithmetic only. First-use inventory and capacity eviction
/// waits are cancelable; all filesystem work is owned by the maintenance worker.
pub fn reserve_storage(
    category: CacheCategory,
    path: &Path,
    bytes: u64,
    active: impl Fn() -> bool,
) -> Result<StorageReservation, StorageAdmissionError> {
    if !active() {
        return Err(StorageAdmissionError::Canceled);
    }
    let inventory = local_index();
    // Protect any existing bytes credited to replacement admission. Acquire
    // outside the ledger lock to preserve mutation -> ledger lock ordering.
    let lease = CacheLease::acquire_while(path.to_path_buf(), &active)
        .ok_or(StorageAdmissionError::Canceled)?;
    let mut eviction_sweep = None;
    let mut _headroom = None;
    loop {
        if !active() {
            return Err(StorageAdmissionError::Canceled);
        }
        let (current, budgets) = {
            let state = SERVICE.state.lock().unwrap();
            (state.index.clone(), state.budgets)
        };
        if !std::sync::Arc::ptr_eq(&inventory, &current) {
            return Err(StorageAdmissionError::Canceled);
        }
        let limit = budgets
            .category_limit_mb(category)
            .map(|mb| mb.saturating_mul(BYTES_PER_MB));
        let mut ledger = inventory.ledger.lock().unwrap_or_else(|e| e.into_inner());
        if ledger.ready || !budgets.any_limit() {
            let extra = ledger.additional(path, bytes);
            let total_fits = budgets.total_limit_mb.is_none_or(|mb| {
                ledger.total_claimed().saturating_add(extra) <= mb.saturating_mul(BYTES_PER_MB)
            });
            if total_fits
                && let Some(ticket) = ledger.reserve(path.to_path_buf(), category, bytes, limit)
            {
                return Ok(StorageReservation {
                    index: inventory.clone(),
                    ticket,
                    _lease: lease,
                });
            }
            if eviction_sweep.is_some_and(|request| ledger.eviction_completed >= request)
                || limit.is_some_and(|limit| bytes > limit)
            {
                return Err(StorageAdmissionError::Capacity(InsufficientCapacity {
                    category,
                    requested_bytes: bytes,
                    limit_bytes: limit.unwrap_or_else(|| {
                        budgets
                            .total_limit_mb
                            .unwrap_or(0)
                            .saturating_mul(BYTES_PER_MB)
                    }),
                    leased_bytes: ledger.claimed(category),
                }));
            }
            if eviction_sweep.is_none() {
                ledger.eviction_requested = ledger.eviction_requested.saturating_add(1);
                eviction_sweep = Some(ledger.eviction_requested);
                ledger.headroom[category.index()] =
                    ledger.headroom[category.index()].saturating_add(extra);
                _headroom = Some(StorageHeadroom {
                    inventory: inventory.clone(),
                    category,
                    bytes: extra,
                });
                drop(ledger);
                request_eviction();
                continue;
            }
        }
        let _ = inventory
            .changed
            .wait_timeout(ledger, Duration::from_millis(25))
            .unwrap_or_else(|e| e.into_inner());
    }
}

/// Returned by `admit_category_storage` when leased (in-use) files plus the new data would
/// exceed the category cap, so eviction cannot make room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InsufficientCapacity {
    pub category: CacheCategory,
    pub requested_bytes: u64,
    pub limit_bytes: u64,
    pub leased_bytes: u64,
}

impl std::fmt::Display for InsufficientCapacity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "insufficient {} cache capacity (limit {} bytes, stored/reserved {} bytes, requested {} bytes)",
            self.category.label(),
            self.limit_bytes,
            self.leased_bytes,
            self.requested_bytes,
        )
    }
}

impl std::error::Error for InsufficientCapacity {}

/// Checks whether `bytes` can fit in `category` under the current budgets.
/// Compatibility check for callers that do not retain a reservation. New writers should
/// use `reserve_storage` to protect capacity until publication. Worker threads only.
pub fn admit_category_storage(
    category: CacheCategory,
    bytes: u64,
) -> Result<(), InsufficientCapacity> {
    match reserve_storage(category, Path::new("<capacity-check>"), bytes, || true) {
        Ok(_reservation) => Ok(()),
        Err(StorageAdmissionError::Capacity(error)) => Err(error),
        Err(StorageAdmissionError::Canceled) => Err(InsufficientCapacity {
            category,
            requested_bytes: bytes,
            limit_bytes: 0,
            leased_bytes: 0,
        }),
    }
}
