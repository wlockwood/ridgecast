//! One completed result and at most one background construction. Superseding
//! requests cancel the worker; only the latest key is retained while it exits.
//!
//! Shared by the per-frame caches (hop distances, graph colors) that compute a
//! value for the current key off the UI thread.

use crate::analysis::jobs::CancellationToken;
use std::sync::{Arc, mpsc};

struct Pending<K, V> {
    key: K,
    generation: u64,
    cancel: CancellationToken,
    rx: mpsc::Receiver<Option<V>>,
}

impl<K, V> Drop for Pending<K, V> {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// The latest requested key, its finished value, and the worker computing it.
pub(super) struct LatestCache<K, V> {
    requested: Option<K>,
    generation: u64,
    ready: Option<Arc<V>>,
    pending: Option<Pending<K, V>>,
}

impl<K, V> Default for LatestCache<K, V> {
    fn default() -> Self {
        Self {
            requested: None,
            generation: 0,
            ready: None,
            pending: None,
        }
    }
}

impl<K: Copy + PartialEq, V: Send + Sync + 'static> LatestCache<K, V> {
    pub(super) fn ready(&self) -> Option<Arc<V>> {
        self.ready.clone()
    }
    /// The key currently requested, if any.
    pub(super) fn requested(&self) -> Option<K> {
        self.requested
    }

    /// Advances the cache for this frame and returns the finished value for `key`, if any.
    ///
    /// A changed key invalidates the ready value and cancels the running worker, whose
    /// result is discarded once it exits. `launch` starts a new worker only when `key` has
    /// no value and the previous worker has finished; it must return without blocking.
    pub(super) fn update_with(
        &mut self,
        key: Option<K>,
        launch: impl FnOnce(K, CancellationToken) -> mpsc::Receiver<Option<V>>,
    ) -> Option<Arc<V>> {
        if key != self.requested {
            self.requested = key;
            self.generation = self.generation.wrapping_add(1);
            if let Some(ready) = self.ready.take() {
                rayon::spawn(move || drop(ready));
            }
            if let Some(pending) = &self.pending {
                pending.cancel.cancel();
            }
        }

        let completed = self
            .pending
            .as_ref()
            .and_then(|pending| match pending.rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(None),
                Err(mpsc::TryRecvError::Empty) => None,
            });
        if let Some(result) = completed
            && let Some(pending) = self.pending.take()
        {
            if Some(pending.key) == self.requested
                && pending.generation == self.generation
                && !pending.cancel.is_canceled()
            {
                self.ready = result.map(Arc::new);
            } else {
                rayon::spawn(move || drop(result));
            }
        }

        if let Some(key) = self.requested
            && self.ready.is_none()
            && self.pending.is_none()
        {
            let cancel = CancellationToken::new();
            self.pending = Some(Pending {
                key,
                generation: self.generation,
                rx: launch(key, cancel.clone()),
                cancel,
            });
        }
        self.ready.clone()
    }
}

#[cfg(test)]
mod retirement_tests {
    use super::*;
    struct RetireSignal(mpsc::Sender<std::thread::ThreadId>);
    impl Drop for RetireSignal {
        fn drop(&mut self) {
            let _ = self.0.send(std::thread::current().id());
        }
    }
    #[test]
    fn invalidated_cache_values_are_released_off_the_ui_thread() {
        let (sender, receiver) = mpsc::channel();
        let mut cache = LatestCache {
            requested: Some(1_u8),
            generation: 0,
            ready: Some(Arc::new(RetireSignal(sender))),
            pending: None,
        };
        cache.update_with(None, |_, _| panic!("inactive cache must not launch"));
        assert_ne!(
            receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            std::thread::current().id()
        );
    }

    #[test]
    fn obsolete_worker_replies_are_released_off_the_ui_thread() {
        let (dropped, dropped_rx) = mpsc::channel();
        let (sender, receiver) = mpsc::channel();
        sender.send(Some(RetireSignal(dropped))).ok().unwrap();
        let mut cache = LatestCache {
            requested: Some(2_u8),
            generation: 2,
            ready: None,
            pending: Some(Pending {
                key: 1,
                generation: 1,
                cancel: CancellationToken::new(),
                rx: receiver,
            }),
        };
        assert!(
            cache
                .update_with(Some(2), |_, _| mpsc::channel().1)
                .is_none()
        );
        assert_ne!(
            dropped_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            std::thread::current().id()
        );
    }
}
