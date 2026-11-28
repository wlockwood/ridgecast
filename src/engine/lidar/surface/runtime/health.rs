//! Complete-job observations for one preparation; controlled probes stay authoritative.
use crate::performance::lidar::{LidarBatchHealth, LidarCompletionKind, LidarObservation};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// One finished job as reported to `BuildRuntimeHealth::observe`.
pub(crate) struct RuntimeSample {
    /// Caller-owned calibration key; a change starts fresh evidence.
    pub scope: String,
    pub kind: LidarCompletionKind,
    pub started: Instant,
    pub finished: Instant,
    pub cohort_jobs: usize,
    pub pipeline_slots: usize,
    /// Upper bound, in seconds, on the CPU time the GPU run was qualified against.
    pub qualified_cpu_upper_seconds: f64,
}

/// Judges whether the GPU is performing as calibrated during one preparation, and suspends it
/// for the rest of that preparation if not. Shared between worker threads; the mutex is held
/// only for short bookkeeping.
#[derive(Default)]
pub(crate) struct BuildRuntimeHealth {
    state: Mutex<State>,
}
#[derive(Default)]
struct State {
    policy: LidarBatchHealth,
    scope: Option<ScopeKey>,
    pending: Option<Pending>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
struct ScopeKey {
    identity: u64,
    jobs: usize,
    slots: usize,
    cpu_upper: u64,
}
/// GPU jobs of the current cohort seen so far; wall time spans earliest start to latest finish.
struct Pending {
    jobs: usize,
    started: Instant,
    finished: Instant,
}
impl BuildRuntimeHealth {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    /// True once the GPU has been judged unhealthy; sticky for this preparation.
    pub(crate) fn suspended(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .policy
            .gpu_suspended
    }
    /// Records a completed job. Cancellations are ignored and CPU jobs discard any partial
    /// cohort. GPU failures and fallbacks suspend the GPU at once. A GPU job with an invalid
    /// shape or timing is fed to the policy as zero wall time so it fails closed. Valid GPU
    /// jobs accumulate until the cohort is complete, then count as one observation whose wall
    /// time is the cohort's (jobs overlap, so durations are not summed).
    pub(crate) fn observe(&self, sample: RuntimeSample) {
        if sample.kind == LidarCompletionKind::Canceled {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.policy.gpu_suspended {
            return;
        }
        match sample.kind {
            LidarCompletionKind::Cpu => {
                state.pending = None;
                return;
            }
            LidarCompletionKind::GpuFailure | LidarCompletionKind::GpuFallback => {
                state.pending = None;
                state.policy.observe_lidar_completion(LidarObservation {
                    kind: sample.kind,
                    wall_seconds: 0.0,
                    qualified_cpu_upper_seconds: 0.0,
                });
                return;
            }
            LidarCompletionKind::Canceled => return,
            LidarCompletionKind::Gpu => {}
        }
        if !matches!(sample.cohort_jobs, 1 | 6)
            || !(1..=sample.cohort_jobs).contains(&sample.pipeline_slots)
            || !sample.qualified_cpu_upper_seconds.is_finite()
            || sample.qualified_cpu_upper_seconds <= 0.0
            || sample
                .finished
                .checked_duration_since(sample.started)
                .is_none_or(|duration| duration.is_zero())
        {
            state.pending = None;
            state.policy.observe_lidar_completion(LidarObservation {
                kind: LidarCompletionKind::Gpu,
                wall_seconds: 0.0,
                qualified_cpu_upper_seconds: sample.qualified_cpu_upper_seconds,
            });
            return;
        }
        // Scope strings are caller-owned probe keys. Store a fixed-size process
        // identity so even an unexpectedly long key cannot grow retained state.
        let mut hasher = DefaultHasher::new();
        sample.scope.hash(&mut hasher);
        let key = ScopeKey {
            identity: hasher.finish(),
            jobs: sample.cohort_jobs,
            slots: sample.pipeline_slots,
            cpu_upper: sample.qualified_cpu_upper_seconds.to_bits(),
        };
        if state.scope != Some(key) {
            state.scope = Some(key);
            state.pending = None;
            state.policy = LidarBatchHealth::default();
        }
        let pending = state.pending.get_or_insert(Pending {
            jobs: 0,
            started: sample.started,
            finished: sample.finished,
        });
        pending.jobs += 1;
        pending.started = pending.started.min(sample.started);
        pending.finished = pending.finished.max(sample.finished);
        if pending.jobs == sample.cohort_jobs {
            let wall_seconds = pending
                .finished
                .duration_since(pending.started)
                .as_secs_f64();
            state.pending = None;
            state.policy.observe_lidar_completion(LidarObservation {
                kind: LidarCompletionKind::Gpu,
                wall_seconds,
                qualified_cpu_upper_seconds: sample.qualified_cpu_upper_seconds,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn sample(
        base: Instant,
        scope: &str,
        kind: LidarCompletionKind,
        jobs: usize,
        start: u64,
        finish: u64,
        upper: f64,
    ) -> RuntimeSample {
        RuntimeSample {
            scope: scope.into(),
            kind,
            started: base + Duration::from_secs(start),
            finished: base + Duration::from_secs(finish),
            cohort_jobs: jobs,
            pipeline_slots: if jobs == 6 { 2 } else { 1 },
            qualified_cpu_upper_seconds: upper,
        }
    }
    fn cohort(health: &BuildRuntimeHealth, base: Instant, scope: &str, wall: u64, upper: f64) {
        for (start, finish) in [(0, 6), (0, 6), (4, 10), (4, 10), (8, wall), (8, wall)] {
            health.observe(sample(
                base,
                scope,
                LidarCompletionKind::Gpu,
                6,
                start,
                finish,
                upper,
            ));
        }
    }
    #[test]
    fn cpu_scaling_wider_qualified_cohorts_keep_valid_health_evidence() {
        let health = BuildRuntimeHealth::new();
        let base = Instant::now();
        for _ in 0..5 {
            for _ in 0..6 {
                let mut observed = sample(base, "wide", LidarCompletionKind::Gpu, 6, 0, 10, 15.0);
                observed.pipeline_slots = 4;
                health.observe(observed);
            }
        }
        assert!(!health.suspended());
    }

    #[test]
    fn five_slow_complete_cohorts_suspend_the_preparation() {
        let health = BuildRuntimeHealth::new();
        let base = Instant::now();
        for _ in 0..4 {
            cohort(&health, base, "dense", 16, 15.0);
            assert!(!health.suspended());
        }
        cohort(&health, base, "dense", 16, 15.0);
        assert!(health.suspended());
    }
    #[test]
    fn parallel_wall_uses_earliest_start_latest_finish_instead_of_sum() {
        let health = BuildRuntimeHealth::new();
        let base = Instant::now();
        for _ in 0..5 {
            cohort(&health, base, "dense", 14, 15.0);
        }
        assert!(!health.suspended());
    }
    #[test]
    fn new_scope_resets_pending_jobs_and_rolling_history() {
        let health = BuildRuntimeHealth::new();
        let base = Instant::now();
        for _ in 0..4 {
            cohort(&health, base, "dense", 16, 15.0);
        }
        for _ in 0..5 {
            health.observe(sample(
                base,
                "dense",
                LidarCompletionKind::Gpu,
                6,
                0,
                16,
                15.0,
            ));
        }
        for _ in 0..4 {
            cohort(&health, base, "sparse", 16, 15.0);
            assert!(!health.suspended());
        }
        cohort(&health, base, "sparse", 16, 15.0);
        assert!(health.suspended());
    }
    #[test]
    fn fallback_and_failure_suspend_immediately_but_canceled_is_ignored() {
        let base = Instant::now();
        for kind in [
            LidarCompletionKind::GpuFallback,
            LidarCompletionKind::GpuFailure,
        ] {
            let health = BuildRuntimeHealth::new();
            health.observe(sample(
                base,
                "dense",
                LidarCompletionKind::Canceled,
                0,
                10,
                0,
                0.0,
            ));
            assert!(!health.suspended());
            health.observe(sample(base, "dense", kind, 6, 0, 1, 15.0));
            assert!(health.suspended());
        }
    }
    #[test]
    fn single_job_scope_and_cpu_reset_do_not_mix_incomplete_groups() {
        let health = BuildRuntimeHealth::new();
        let base = Instant::now();
        for _ in 0..5 {
            health.observe(sample(
                base,
                "dense",
                LidarCompletionKind::Gpu,
                6,
                0,
                16,
                15.0,
            ));
        }
        health.observe(sample(
            base,
            "dense",
            LidarCompletionKind::Cpu,
            6,
            0,
            1,
            15.0,
        ));
        for _ in 0..5 {
            health.observe(sample(
                base,
                "dense",
                LidarCompletionKind::Gpu,
                6,
                0,
                16,
                15.0,
            ));
        }
        assert!(!health.suspended());
        for _ in 0..4 {
            health.observe(sample(
                base,
                "single",
                LidarCompletionKind::Gpu,
                1,
                0,
                16,
                15.0,
            ));
            assert!(!health.suspended());
        }
        health.observe(sample(
            base,
            "single",
            LidarCompletionKind::Gpu,
            1,
            0,
            16,
            15.0,
        ));
        assert!(health.suspended());
    }
    #[test]
    fn invalid_gpu_observation_fails_closed_and_suspension_is_sticky() {
        let health = BuildRuntimeHealth::new();
        let base = Instant::now();
        health.observe(sample(
            base,
            "dense",
            LidarCompletionKind::Gpu,
            6,
            10,
            0,
            15.0,
        ));
        assert!(health.suspended());
        health.observe(sample(
            base,
            "other",
            LidarCompletionKind::Gpu,
            1,
            0,
            1,
            15.0,
        ));
        assert!(health.suspended());
    }

    #[test]
    fn concurrent_observers_share_one_bounded_preparation_state() {
        let health = BuildRuntimeHealth::new();
        let base = Instant::now();
        std::thread::scope(|threads| {
            for _ in 0..30 {
                let health = health.clone();
                threads.spawn(move || {
                    health.observe(sample(
                        base,
                        "dense",
                        LidarCompletionKind::Gpu,
                        6,
                        0,
                        16,
                        15.0,
                    ));
                });
            }
        });
        assert!(health.suspended());
        assert!(health.state.lock().unwrap().pending.is_none());
        assert!(std::mem::size_of::<BuildRuntimeHealth>() + 64 < 512);
    }

    #[test]
    fn canceled_jobs_leave_pending_evidence_untouched() {
        let health = BuildRuntimeHealth::new();
        let base = Instant::now();
        for _ in 0..5 {
            health.observe(sample(
                base,
                "dense",
                LidarCompletionKind::Gpu,
                6,
                0,
                16,
                15.0,
            ));
        }
        health.observe(sample(
            base,
            "other",
            LidarCompletionKind::Canceled,
            0,
            10,
            0,
            0.0,
        ));
        assert_eq!(
            health.state.lock().unwrap().pending.as_ref().unwrap().jobs,
            5
        );
        health.observe(sample(
            base,
            "dense",
            LidarCompletionKind::Gpu,
            6,
            0,
            16,
            15.0,
        ));
        assert!(health.state.lock().unwrap().pending.is_none());
        for _ in 0..3 {
            cohort(&health, base, "dense", 16, 15.0);
        }
        assert!(!health.suspended());
        cohort(&health, base, "dense", 16, 15.0);
        assert!(health.suspended());
    }
}
