//! Shared retention allowance for decoded terrain and prepared surfaces.
//! System queries and idle eviction run on one background thread. Sampling paths
//! only read atomics; the allocation ledger is touched on publication/eviction.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Once, Weak};
use std::time::Duration;

const MIB: u64 = 1024 * 1024;
const FALLBACK_BYTES: u64 = 512 * MIB;

#[derive(Clone, Copy, Debug)]
struct SystemMemory {
    total: u64,
    available: u64,
}

fn retention_target(memory: Option<SystemMemory>, resident: u64) -> u64 {
    let Some(memory) = memory.filter(|m| m.total > 0 && m.available <= m.total) else {
        return FALLBACK_BYTES;
    };
    // Preserve 10% for the OS/other applications, between 512 MiB and 4 GiB.
    // Add our own resident allocations back before applying the reserve: using
    // available RAM alone would shrink the cache merely because it filled up.
    let reserve = (memory.total / 10).clamp(512 * MIB, 4096 * MIB);
    (memory.total / 5).min(
        resident
            .saturating_add(memory.available)
            .saturating_sub(reserve),
    )
}

struct Allocation {
    owners: Vec<Weak<dyn Send + Sync>>,
    bytes: u64,
}

struct Participant {
    owner: Weak<dyn Send + Sync>,
    trim: Arc<dyn Fn() + Send + Sync>,
}

pub(crate) struct Budget {
    allocations: Mutex<HashMap<(u8, usize), Allocation>>,
    participants: Mutex<Vec<Participant>>,
    target: AtomicU64,
    resident: AtomicU64,
    total: AtomicU64,
    available: AtomicU64,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            allocations: Mutex::new(HashMap::new()),
            participants: Mutex::new(Vec::new()),
            target: AtomicU64::new(FALLBACK_BYTES),
            resident: AtomicU64::new(0),
            total: AtomicU64::new(0),
            available: AtomicU64::new(0),
        }
    }
}

impl Budget {
    pub(crate) fn track<T: Send + Sync + 'static>(&self, value: &Arc<T>, bytes: u64) {
        self.track_allocation(value, (0, Arc::as_ptr(value) as usize), bytes);
    }

    pub(crate) fn track_allocation<T: Send + Sync + 'static>(
        &self,
        value: &Arc<T>,
        key: (u8, usize),
        bytes: u64,
    ) {
        let erased: Arc<dyn Send + Sync> = value.clone();
        let owner = Arc::downgrade(&erased);
        let mut allocations = self.allocations.lock().unwrap_or_else(|e| e.into_inner());
        allocations
            .entry(key)
            .and_modify(|old| {
                old.owners.retain(|owner| owner.strong_count() > 0);
                if old.owners.is_empty() {
                    old.bytes = bytes;
                } else {
                    old.bytes = old.bytes.max(bytes);
                }
                if !old.owners.iter().any(|old| old.ptr_eq(&owner)) {
                    old.owners.push(owner.clone());
                }
            })
            .or_insert(Allocation {
                owners: vec![owner],
                bytes,
            });
    }

    pub(crate) fn resident_bytes(&self) -> u64 {
        let mut allocations = self.allocations.lock().unwrap_or_else(|e| e.into_inner());
        allocations.retain(|_, allocation| {
            allocation.owners.retain(|owner| owner.strong_count() > 0);
            !allocation.owners.is_empty()
        });
        let bytes = allocations
            .values()
            .fold(0u64, |sum, a| sum.saturating_add(a.bytes));
        self.resident.store(bytes, Ordering::Relaxed);
        bytes
    }

    pub(crate) fn allowance(&self, own_bytes: u64) -> u64 {
        self.target
            .load(Ordering::Relaxed)
            .saturating_sub(self.resident_bytes().saturating_sub(own_bytes))
    }

    pub(crate) fn target_bytes(&self) -> u64 {
        self.target.load(Ordering::Relaxed)
    }

    fn refresh(&self, memory: Option<SystemMemory>) {
        let resident = self.resident_bytes();
        self.target
            .store(retention_target(memory, resident), Ordering::Relaxed);
        self.total
            .store(memory.map_or(0, |m| m.total), Ordering::Relaxed);
        self.available
            .store(memory.map_or(0, |m| m.available), Ordering::Relaxed);
    }
}

static BUDGET: LazyLock<Arc<Budget>> = LazyLock::new(|| Arc::new(Budget::default()));
static START: Once = Once::new();

pub(crate) fn budget() -> Arc<Budget> {
    BUDGET.clone()
}

#[cfg(test)]
pub(crate) fn test_budget(target: u64) -> Arc<Budget> {
    Arc::new(Budget {
        target: AtomicU64::new(target),
        ..Default::default()
    })
}

/// Local allowance after counting allocations retained by other caches/workers.
pub(crate) fn allowance(own_bytes: u64) -> u64 {
    BUDGET.allowance(own_bytes)
}

pub(crate) fn target_bytes() -> u64 {
    BUDGET.target.load(Ordering::Relaxed)
}

pub(crate) fn register_cache<T, F>(cache: &Arc<T>, trim: F)
where
    T: Send + Sync + 'static,
    F: Fn(&T) + Send + Sync + 'static,
{
    let weak = Arc::downgrade(cache);
    let erased: Arc<dyn Send + Sync> = cache.clone();
    BUDGET
        .participants
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Participant {
            owner: Arc::downgrade(&erased),
            trim: Arc::new(move || {
                if let Some(cache) = weak.upgrade() {
                    trim(&cache);
                }
            }),
        });
    START.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("decoded-cache-memory".into())
            .spawn(|| {
                loop {
                    BUDGET.refresh(sampled_memory());
                    // Drop the participant lock before entering any cache/ledger lock.
                    let callbacks = {
                        let mut participants = BUDGET
                            .participants
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        participants.retain(|p| p.owner.strong_count() > 0);
                        participants
                            .iter()
                            .map(|p| p.trim.clone())
                            .collect::<Vec<_>>()
                    };
                    for trim in callbacks {
                        trim();
                    }
                    BUDGET.resident_bytes();
                    std::thread::sleep(Duration::from_secs(5));
                }
            });
    });
}

/// Cached readout: safe to call from the UI without querying the OS or scanning caches.
#[derive(Clone, Copy)]
pub(crate) struct Snapshot {
    pub target_bytes: u64,
    pub resident_bytes: u64,
    pub total_bytes: u64,
    pub available_bytes: u64,
}

pub(crate) fn snapshot() -> Snapshot {
    Snapshot {
        target_bytes: target_bytes(),
        resident_bytes: BUDGET.resident.load(Ordering::Relaxed),
        total_bytes: BUDGET.total.load(Ordering::Relaxed),
        available_bytes: BUDGET.available.load(Ordering::Relaxed),
    }
}

/// What the background sampler feeds the budget. Unit tests get a fixed machine instead of the
/// host's live figures: free memory on a long-running or busy developer machine varies by
/// gigabytes between runs, which made the LiDAR working-set tests pass or fail with it.
/// `host_memory` itself is still exercised by `native_memory_reading_is_sane_when_supported`.
fn sampled_memory() -> Option<SystemMemory> {
    #[cfg(test)]
    {
        const GIB: u64 = 1024 * MIB;
        Some(SystemMemory {
            total: 16 * GIB,
            available: 12 * GIB,
        })
    }
    #[cfg(not(test))]
    {
        host_memory()
    }
}

#[cfg(windows)]
fn host_memory() -> Option<SystemMemory> {
    // MEMORYSTATUSEX: https://learn.microsoft.com/windows/win32/api/sysinfoapi/ns-sysinfoapi-memorystatusex
    #[repr(C)]
    #[derive(Default)]
    struct MemoryStatus {
        length: u32,
        load: u32,
        total_physical: u64,
        available_physical: u64,
        total_page_file: u64,
        available_page_file: u64,
        total_virtual: u64,
        available_virtual: u64,
        available_extended_virtual: u64,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(status: *mut MemoryStatus) -> i32;
    }
    let mut status = MemoryStatus {
        length: std::mem::size_of::<MemoryStatus>() as u32,
        ..Default::default()
    };
    // Correctly sized writable repr(C) object; length is required by the API.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return None;
    }
    Some(SystemMemory {
        total: status.total_physical,
        available: status.available_physical,
    })
}

#[cfg(target_os = "linux")]
fn host_memory() -> Option<SystemMemory> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let field = |name: &str| -> Option<u64> {
        text.lines().find_map(|line| {
            let mut words = line.split_whitespace();
            (words.next()? == name)
                .then(|| words.next()?.parse::<u64>().ok()?.checked_mul(1024))
                .flatten()
        })
    };
    let mut memory = SystemMemory {
        total: field("MemTotal:")?,
        available: field("MemAvailable:")?,
    };
    // Account for cgroup v2 container/service limits, including parent limits.
    if let Ok(groups) = std::fs::read_to_string("/proc/self/cgroup")
        && let Some(group) = groups.lines().find_map(|line| line.strip_prefix("0::"))
    {
        let root = std::path::Path::new("/sys/fs/cgroup");
        let relative = std::path::Path::new(group.trim_start_matches('/'));
        if !relative
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            let mut path = root.join(relative);
            loop {
                let max = std::fs::read_to_string(path.join("memory.max"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok());
                let used = std::fs::read_to_string(path.join("memory.current"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok());
                if let (Some(max), Some(used)) = (max, used) {
                    memory.total = memory.total.min(max);
                    memory.available = memory.available.min(max.saturating_sub(used));
                }
                if path == root || !path.pop() {
                    break;
                }
            }
        }
    }
    Some(memory)
}

#[cfg(target_os = "macos")]
fn host_memory() -> Option<SystemMemory> {
    use std::ffi::{CStr, c_char, c_int, c_void};
    unsafe extern "C" {
        // libSystem, always linked on macOS.
        fn sysctlbyname(
            name: *const c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *mut c_void,
            newlen: usize,
        ) -> c_int;
    }
    // Reads an integer sysctl that the kernel reports as either 32 or 64 bits.
    fn read(name: &CStr) -> Option<u64> {
        let mut value = 0u64;
        let mut length = std::mem::size_of::<u64>();
        // `value` is a writable 8-byte buffer and `length` holds its size; the
        // name is NUL-terminated. macOS is little-endian, so a 4-byte result
        // lands in the low half of the zeroed `value`.
        let status = unsafe {
            sysctlbyname(
                name.as_ptr(),
                (&mut value as *mut u64).cast(),
                &mut length,
                std::ptr::null_mut(),
                0,
            )
        };
        (status == 0 && (length == 4 || length == 8)).then_some(value)
    }
    let total = read(c"hw.memsize")?;
    let page = read(c"hw.pagesize")?;
    // Free and speculative pages are immediately usable; file-backed and
    // purgeable pages are reclaimed on demand, as for Linux's MemAvailable.
    let free = read(c"vm.page_free_count")?;
    let reclaimable: u64 = [
        c"vm.page_speculative_count",
        c"vm.page_pageable_external_count",
        c"vm.page_purgeable_count",
    ]
    .into_iter()
    .filter_map(read)
    .sum();
    let available = free
        .saturating_add(reclaimable)
        .saturating_mul(page)
        .min(total);
    Some(SystemMemory { total, available })
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
#[cfg_attr(test, allow(dead_code))]
fn host_memory() -> Option<SystemMemory> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    const GIB: u64 = 1024 * MIB;

    #[test]
    fn high_memory_machine_can_retain_more_than_two_gib() {
        assert_eq!(
            retention_target(
                Some(SystemMemory {
                    total: 64 * GIB,
                    available: 40 * GIB
                }),
                0
            ),
            64 * GIB / 5
        );
    }

    #[test]
    fn filling_cache_does_not_reduce_its_own_allowance() {
        let empty = retention_target(
            Some(SystemMemory {
                total: 64 * GIB,
                available: 20 * GIB,
            }),
            0,
        );
        let filled = retention_target(
            Some(SystemMemory {
                total: 64 * GIB,
                available: 8 * GIB,
            }),
            12 * GIB,
        );
        assert_eq!(empty, filled);
    }

    #[test]
    fn pressure_reclaims_existing_residency_and_leaves_a_reserve() {
        assert_eq!(
            retention_target(
                Some(SystemMemory {
                    total: 64 * GIB,
                    available: GIB
                }),
                8 * GIB
            ),
            5 * GIB
        );
        assert_eq!(
            retention_target(
                Some(SystemMemory {
                    total: 8 * GIB,
                    available: 0
                }),
                0
            ),
            0
        );
        assert_eq!(retention_target(None, 0), 512 * MIB);
    }

    #[test]
    fn shared_payloads_count_once_and_remain_charged_while_a_worker_pins_them() {
        let budget = Budget::default();
        let main = Arc::new(vec![0u8; 32]);
        let worker = main.clone();
        budget.track(&main, 32);
        budget.track(&worker, 32);
        assert_eq!(budget.resident_bytes(), 32);
        drop(main);
        assert_eq!(budget.resident_bytes(), 32);
        drop(worker);
        assert_eq!(budget.resident_bytes(), 0);
    }

    #[test]
    fn sources_and_workers_share_one_allowance() {
        let budget = Budget::default();
        budget.target.store(100, Ordering::Relaxed);
        let terrain = Arc::new(1u8);
        let surface = Arc::new(2u8);
        budget.track(&terrain, 60);
        budget.track(&surface, 30);
        assert_eq!(budget.allowance(60), 70);
        assert_eq!(budget.allowance(30), 40);
        drop(terrain);
        assert_eq!(budget.allowance(30), 100);
    }

    #[test]
    fn native_memory_reading_is_sane_when_supported() {
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        {
            let memory = host_memory().expect("native memory query");
            assert!(memory.total > 0);
            assert!(memory.available <= memory.total);
            println!(
                "physical memory: {:.1} GiB total, {:.1} GiB available; auto target {:.1} GiB",
                memory.total as f64 / GIB as f64,
                memory.available as f64 / GIB as f64,
                retention_target(Some(memory), 0) as f64 / GIB as f64
            );
        }
    }
}
