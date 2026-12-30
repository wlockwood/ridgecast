//! Cancellable single-flight ownership, without serializing unrelated requests.
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

#[derive(Default)]
pub(super) struct BuildCoordinator {
    keys: Mutex<HashMap<String, Weak<Slot>>>,
}
#[derive(Default)]
struct Slot {
    busy: Mutex<bool>,
    wake: Condvar,
}
pub(super) struct BuildTicket {
    slot: Arc<Slot>,
}
impl BuildCoordinator {
    /// Blocks until `key` is free and returns a ticket that holds it until dropped. Returns `None`
    /// if `canceled` turns true (polled every 10 ms) while waiting; a canceled waiter never
    /// affects the current owner. Different keys never wait on each other.
    pub(super) fn acquire(&self, key: &str, canceled: &dyn Fn() -> bool) -> Option<BuildTicket> {
        if canceled() {
            return None;
        }
        let slot = {
            let mut keys = self.keys.lock().unwrap_or_else(|e| e.into_inner());
            // The map holds only Weak slots, so entries with no ticket or waiter left are pruned here.
            keys.retain(|_, slot| slot.strong_count() > 0);
            if let Some(slot) = keys.get(key).and_then(Weak::upgrade) {
                slot
            } else {
                let slot = Arc::new(Slot::default());
                keys.insert(key.to_owned(), Arc::downgrade(&slot));
                slot
            }
        };
        let mut busy = slot.busy.lock().unwrap_or_else(|e| e.into_inner());
        while *busy {
            if canceled() {
                return None;
            }
            busy = slot
                .wake
                .wait_timeout(busy, Duration::from_millis(10))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if canceled() {
            return None;
        }
        *busy = true;
        drop(busy);
        Some(BuildTicket { slot })
    }
}
impl Drop for BuildTicket {
    fn drop(&mut self) {
        *self.slot.busy.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.slot.wake.notify_all();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    #[test]
    fn independent_keys_overlap_with_one_queued_item() {
        let gate = BuildCoordinator::default();
        let first = gate.acquire("a", &|| false).unwrap();
        let second = gate.acquire("b", &|| false).unwrap();
        assert!(!Arc::ptr_eq(&first.slot, &second.slot));
    }
    #[test]
    fn same_key_builds_once_for_two_consumers() {
        let gate = Arc::new(BuildCoordinator::default());
        let first = gate.acquire("a", &|| false).unwrap();
        let observed = Arc::new(AtomicBool::new(false));
        std::thread::scope(|scope| {
            let gate = gate.clone();
            let completed = observed.clone();
            let original = first.slot.clone();
            scope.spawn(move || {
                let second = gate.acquire("a", &|| false).unwrap();
                assert!(Arc::ptr_eq(&original, &second.slot));
                completed.store(true, Ordering::Release);
            });
            assert!(!observed.load(Ordering::Acquire));
            drop(first);
        });
        assert!(observed.load(Ordering::Acquire));
    }
    #[test]
    fn cancel_one_waiter_does_not_cancel_other_owner() {
        let gate = BuildCoordinator::default();
        let first = gate.acquire("a", &|| false).unwrap();
        assert!(gate.acquire("a", &|| true).is_none());
        assert!(*first.slot.busy.lock().unwrap());
        drop(first);
        assert!(gate.acquire("a", &|| false).is_some());
    }
}
