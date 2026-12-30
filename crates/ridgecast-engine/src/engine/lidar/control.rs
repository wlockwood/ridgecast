//! Cancellation ownership shared by one surface job and its acquisition waiters.

/// Shared acquisitions implement this with live flight demand. Canceling one
/// waiter must not cancel a transfer that still has another interested waiter.
/// Queries must be cheap and nonblocking; generation is fixed for the flight.
pub(crate) trait TransferInterest: Send + Sync {
    fn is_interested(&self) -> bool;
    fn download_generation(&self) -> u64;
}

// Production acquisition flights implement TransferInterest directly. These
// fixtures exercise independent cancellation and global download cancellation.
#[cfg(test)]
pub(super) use fixtures::{JobCancellation, SurfaceControl};

#[cfg(test)]
mod fixtures {
    use super::super::{SurfaceError, SurfaceResult};
    use super::TransferInterest;
    use crate::engine::download_tracker;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    /// How a job learns it was superseded: either an explicit flag, or a shared counter that has
    /// moved past the value captured when the job started.
    #[derive(Clone, Debug)]
    pub(crate) enum JobCancellation {
        Flag(Arc<AtomicBool>),
        Generation {
            current: Arc<AtomicU64>,
            expected: u64,
        },
    }

    impl JobCancellation {
        pub(crate) fn from_flag(flag: Arc<AtomicBool>) -> Self {
            Self::Flag(flag)
        }

        pub(crate) fn from_generation(current: Arc<AtomicU64>, expected: u64) -> Self {
            Self::Generation { current, expected }
        }

        pub(crate) fn is_cancelled(&self) -> bool {
            match self {
                Self::Flag(flag) => flag.load(Ordering::Acquire),
                Self::Generation { current, expected } => {
                    current.load(Ordering::Acquire) != *expected
                }
            }
        }
    }

    /// A job's cancellation plus the global download-cancel generation captured at start.
    /// `cancel_all` invalidates only the generation, so it stops new work and transfers
    /// (`check_execution`) without making already-cached results look canceled (`check_job`).
    #[derive(Clone, Debug)]
    pub(crate) struct SurfaceControl {
        job: JobCancellation,
        download_generation: u64,
    }

    impl SurfaceControl {
        /// Generation is captured by the owner before planning, never by an inner phase.
        pub(crate) fn new(job: JobCancellation, download_generation: u64) -> Self {
            Self {
                job,
                download_generation,
            }
        }

        /// Errs with a canceled error only if this job itself was canceled or superseded.
        pub(crate) fn check_job(&self) -> SurfaceResult<()> {
            if self.job.is_cancelled() {
                Err(SurfaceError::canceled())
            } else {
                Ok(())
            }
        }

        /// `check_job` plus the global download-cancel generation. Use before starting or continuing
        /// network and extraction work; use `check_job` when only consuming cached output.
        pub(crate) fn check_execution(&self) -> SurfaceResult<()> {
            self.check_job()?;
            if download_tracker::is_cancel_generation_current(self.download_generation) {
                Ok(())
            } else {
                Err(SurfaceError::canceled())
            }
        }
    }
    impl TransferInterest for SurfaceControl {
        fn is_interested(&self) -> bool {
            !self.job.is_cancelled()
        }
        fn download_generation(&self) -> u64 {
            self.download_generation
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::download_tracker;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    #[test]
    fn originating_flags_and_versions_remain_live() {
        let flag = Arc::new(AtomicBool::new(false));
        let owned = JobCancellation::from_flag(flag.clone());
        assert!(!owned.is_cancelled());
        flag.store(true, Ordering::Release);
        assert!(owned.is_cancelled());
        let version = Arc::new(AtomicU64::new(7));
        let owned = JobCancellation::from_generation(version.clone(), 7);
        assert!(!owned.is_cancelled());
        version.store(8, Ordering::Release);
        assert!(owned.is_cancelled());
    }

    #[test]
    fn cancel_all_stops_execution_but_does_not_cancel_cached_job_consumption() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let control = SurfaceControl::new(
            JobCancellation::from_flag(Arc::new(AtomicBool::new(false))),
            download_tracker::cancel_all_generation(),
        );
        assert!(control.check_execution().is_ok());
        download_tracker::cancel_all();
        assert!(control.check_job().is_ok());
        assert_eq!(
            control.check_execution().unwrap_err().code,
            super::super::SurfaceErrorCode::Canceled
        );
    }
}
