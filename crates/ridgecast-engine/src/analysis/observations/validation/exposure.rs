//! Process-local, bounded recording-use ledger. Only workers lock the map.
//! Publishing or abandoning a report needs just one atomic state transition.
use super::{Fingerprint, ObservationSet, Outcome, invalid};
use crate::analysis::{jobs::CancellationToken, observations::score::DataVersion};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
};

const MAX_RECORDINGS: usize = 4096;
const FREE: u8 = 0;
// The low bits mark pending views. The same bits shifted up mark spent views.
const SPENT_SHIFT: u32 = 2;
type Ledger = BTreeMap<Fingerprint, Arc<AtomicU8>>;
static RECORDINGS: Mutex<Ledger> = Mutex::new(Ledger::new());

#[derive(Clone, Copy)]
pub(super) enum View {
    Rssi = 1,
    Delivery = 2,
    Both = 3,
}

fn ledger() -> Outcome<std::sync::MutexGuard<'static, Ledger>> {
    RECORDINGS
        .lock()
        .map_err(|_| invalid("Cannot check previous evaluations."))
}

/// Worker-side RSSI lookup for a reimported recording or changed station bindings.
pub fn recording_spent(set: &ObservationSet) -> Outcome<bool> {
    Ok(ledger()?
        .get(&set.manifest.sha256)
        .is_some_and(|slot| slot.load(Ordering::Acquire) >> SPENT_SHIFT & View::Rssi as u8 != 0))
}

pub(super) struct Reservation {
    slot: Arc<AtomicU8>,
    held: u8,
}

impl Reservation {
    pub(super) fn acquire(
        source: Fingerprint,
        view: View,
        require_fresh: bool,
    ) -> Outcome<Option<Self>> {
        Self::reserve(&mut *ledger()?, source, view, require_fresh)
    }

    fn reserve(
        entries: &mut Ledger,
        source: Fingerprint,
        view: View,
        require_fresh: bool,
    ) -> Outcome<Option<Self>> {
        if entries.len() >= MAX_RECORDINGS && !entries.contains_key(&source) {
            entries.retain(|_, slot| slot.load(Ordering::Acquire) != FREE);
            if entries.len() >= MAX_RECORDINGS {
                return Err(invalid(
                    "Session limit of 4096 reserved or inspected recordings reached. No new test or comparison can be opened.",
                ));
            }
        }
        let slot = entries.entry(source).or_default();
        let requested = view as u8;
        let mut state = slot.load(Ordering::Acquire);
        loop {
            let spent = state >> SPENT_SHIFT;
            let held = requested & !spent;
            if require_fresh && held != requested {
                return Err(invalid(
                    "This recording has already been inspected. Use fresh evidence.",
                ));
            }
            if held == FREE {
                return Ok(None);
            }
            if state & held != 0 {
                return Err(invalid(
                    "A comparison or validation of this recording is pending. Finish or cancel it first.",
                ));
            }
            match slot.compare_exchange_weak(
                state,
                state | held,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Ok(Some(Self {
                        slot: slot.clone(),
                        held,
                    }));
                }
                Err(current) => state = current,
            }
        }
    }

    fn commit(mut self) {
        // Only this reservation can change its pending bits, and its spent
        // bits are still clear. Flip both sets without touching other views.
        self.slot
            .fetch_xor(self.held | (self.held << SPENT_SHIFT), Ordering::Release);
        self.held = FREE;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.held != FREE {
            self.slot.fetch_and(!self.held, Ordering::Release);
        }
    }
}

/// Opaque until the consumer publishes the result against its current data.
/// Dropping a stale or canceled reply releases any outstanding reservation.
#[must_use]
pub struct Pending<T> {
    report: Box<T>,
    reservation: Option<Reservation>,
    cancel: CancellationToken,
    // Archives have no live generation. A live study may lack data entirely.
    generation: Option<Option<DataVersion>>,
}

impl<T: Send + 'static> Pending<T> {
    pub(super) fn new(
        report: T,
        reservation: Option<Reservation>,
        cancel: &CancellationToken,
        generation: Option<Option<DataVersion>>,
    ) -> Self {
        Self {
            report: Box::new(report),
            reservation,
            cancel: cancel.clone(),
            generation,
        }
    }

    pub fn accept(self, current: Option<DataVersion>) -> Option<T> {
        if self.cancel.is_canceled() || self.generation.is_some_and(|expected| expected != current)
        {
            self.discard();
            return None;
        }
        if let Some(reservation) = self.reservation {
            reservation.commit();
        }
        Some(*self.report)
    }

    pub(in super::super) fn publish(self, current: Option<DataVersion>) -> Outcome<T> {
        self.cancel.check()?;
        self.accept(current)
            .ok_or_else(|| invalid("Cache changed during comparison. Retry with stable data."))
    }

    /// Release immediately, deferring destruction of large report buffers.
    pub fn discard(self) {
        drop(self.reservation);
        rayon::spawn(move || drop(self.report));
    }
}

#[cfg(test)]
pub(super) fn simulate_restart(source: Fingerprint) {
    ledger().unwrap().remove(&source);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observation_holdout_groups_ledger_bounds_and_reuse() {
        let mut local = Ledger::new();
        let key = |i: usize| {
            let mut k = [0; 32];
            k[..8].copy_from_slice(&(i as u64).to_le_bytes());
            k
        };
        let held = Reservation::reserve(&mut local, key(0), View::Rssi, true).unwrap();
        for i in 1..MAX_RECORDINGS {
            Reservation::reserve(&mut local, key(i), View::Rssi, true)
                .unwrap()
                .unwrap()
                .commit();
        }
        assert!(Reservation::reserve(&mut local, key(MAX_RECORDINGS), View::Rssi, true).is_err());
        drop(held);
        let _next =
            Reservation::reserve(&mut local, key(MAX_RECORDINGS), View::Rssi, true).unwrap();
        assert_eq!(local.len(), MAX_RECORDINGS);
        assert!(Reservation::reserve(&mut local, key(1), View::Rssi, true).is_err());
        assert!(
            Reservation::reserve(&mut local, key(1), View::Rssi, false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn observation_holdout_delivery_and_rssi_reservations_preserve_each_other() {
        let mut local = Ledger::new();
        let source = [1; 32];
        let rssi = Reservation::reserve(&mut local, source, View::Rssi, true)
            .unwrap()
            .unwrap();
        let delivery = Reservation::reserve(&mut local, source, View::Delivery, true)
            .unwrap()
            .unwrap();
        rssi.commit();
        assert!(Reservation::reserve(&mut local, source, View::Both, false).is_err());
        drop(delivery);

        // Reopening an inspected view is allowed, but still lock any unseen view.
        let comparison = Reservation::reserve(&mut local, source, View::Both, false)
            .unwrap()
            .unwrap();
        assert!(
            Reservation::reserve(&mut local, source, View::Rssi, false)
                .unwrap()
                .is_none()
        );
        comparison.commit();
        assert!(Reservation::reserve(&mut local, source, View::Delivery, true).is_err());
        assert!(Reservation::reserve(&mut local, source, View::Rssi, true).is_err());

        let delivery_only = [2; 32];
        Reservation::reserve(&mut local, delivery_only, View::Delivery, true)
            .unwrap()
            .unwrap()
            .commit();
        assert!(
            Reservation::reserve(&mut local, delivery_only, View::Rssi, true)
                .unwrap()
                .is_some()
        );
    }
}
