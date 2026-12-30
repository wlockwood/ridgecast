//! Worker limits for the scheduler and model. Trace truncation alone is nonfatal.
use super::{SimError, scenario::Limits, trace::Recorder};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum Exhaustion {
    Events,
    PendingEvents,
    Work,
    Memory,
    SameTick,
}

// Room for simultaneous deliveries and callbacks across all 64 radios.
pub(super) const MAX_AT_TICK: u32 = 65_536;
// Includes emissions, origins, active/pending signals, receiver events and
// one policy response. The arrival index may use at most one quarter.
pub(super) const RECEIVER_SCRATCH: usize = 64 * 1024;

pub(super) struct Budget {
    pub limits: Limits,
    work_left: u64,
    bytes_left: u64,
    /// Optional report diagnostics borrow unused memory. Reclaim it before
    /// any model allocation, including the peak of a vector reallocation.
    pub diagnostics: Recorder,
}

impl Budget {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            work_left: limits.work_units,
            bytes_left: limits.memory_bytes,
            diagnostics: Recorder::default(),
        }
    }

    pub fn work(&mut self, units: u64) -> Result<(), SimError> {
        self.work_left = self
            .work_left
            .checked_sub(units)
            .ok_or(SimError::Exhausted(Exhaustion::Work))?;
        Ok(())
    }

    pub fn reserve(&mut self, bytes: u64) -> Result<(), SimError> {
        self.bytes_left = self.bytes_left.checked_sub(bytes).ok_or(NO_MEMORY)?;
        self.diagnostics.fit_in(self.bytes_left);
        Ok(())
    }

    /// Budget retained capacities, including the old buffer during reallocation.
    /// The immutable prepared input is shared and outside this run's working storage.
    pub fn growth<T>(&mut self, capacity: usize) -> Result<usize, SimError> {
        let extra = capacity.max(1);
        let bytes = |n: usize| {
            n.checked_mul(size_of::<T>())
                .map(|v| v as u64)
                .ok_or(NO_MEMORY)
        };
        let peak = bytes(capacity.checked_add(extra).ok_or(NO_MEMORY)?)?;
        self.diagnostics
            .fit_in(self.bytes_left.checked_sub(peak).ok_or(NO_MEMORY)?);
        self.reserve(bytes(extra)?)?;
        Ok(extra)
    }
}

pub(super) const NO_MEMORY: SimError = SimError::Exhausted(Exhaustion::Memory);

pub(super) fn push<T>(vec: &mut Vec<T>, item: T, budget: &mut Budget) -> Result<(), SimError> {
    if vec.len() == vec.capacity() {
        vec.try_reserve_exact(budget.growth::<T>(vec.capacity())?)
            .map_err(|_| NO_MEMORY)?;
    }
    vec.push(item);
    Ok(())
}
