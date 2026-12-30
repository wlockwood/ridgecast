//! Whole-path worker selection requires a previously observed exact source plan.
use super::*;
use crate::performance::lidar::{LidarDecision, LidarProbe, LidarWorkDescriptor};
use std::collections::VecDeque;

/// Raster size class (cells per side) and density bucket seen when an exact plan last completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ObservedClass {
    pub side: usize,
    /// True at 2 or more accepted returns per cell; false at 1/64 or fewer.
    pub dense: bool,
}
/// Bounded (128-entry, oldest evicted) memory of plan identity to `ObservedClass`.
#[derive(Default)]
struct ObservedPlans(VecDeque<([u8; 32], ObservedClass)>);
impl ObservedPlans {
    fn remember(&mut self, identity: [u8; 32], class: ObservedClass) {
        self.0.retain(|(key, _)| *key != identity);
        if self.0.len() == 128 {
            self.0.pop_front();
        }
        self.0.push_back((identity, class));
    }
    fn get(&self, identity: [u8; 32]) -> Option<ObservedClass> {
        self.0
            .iter()
            .find(|(key, _)| *key == identity)
            .map(|(_, class)| *class)
    }
    fn forget(&mut self, identity: [u8; 32]) {
        self.0.retain(|(key, _)| *key != identity);
    }
}
fn choose(probes: &[LidarProbe], work: &LidarWorkDescriptor) -> LidarDecision {
    crate::performance::lidar::select_lidar_execution(probes, work)
}

static OBSERVED: LazyLock<Mutex<ObservedPlans>> =
    LazyLock::new(|| Mutex::new(ObservedPlans::default()));
thread_local! {
    static ORIGINAL_ALLOWANCE: Cell<Option<usize>> = const { Cell::new(None) };
}
/// Worker count the caller originally allowed, even when `PreparationExecution` runs decode on a
/// smaller measured pool. Finishing compares GPU evidence against this CPU baseline.
pub(super) fn original_allowance() -> usize {
    ORIGINAL_ALLOWANCE
        .with(|v| v.get())
        .unwrap_or_else(|| current_config().workers)
}
/// Execution choice made before decode: the config to run under, the original worker allowance,
/// and a per-job time estimate when calibration covers this plan.
pub(crate) struct PreparationExecution {
    config: CompileConfig,
    allowance: usize,
    pub estimate: Option<crate::performance::Estimate>,
}
impl PreparationExecution {
    /// Runs `work` under the chosen config while exposing the original allowance.
    pub fn run<T>(&self, work: impl FnOnce() -> T) -> T {
        let previous = ORIGINAL_ALLOWANCE.with(|v| v.replace(Some(self.allowance)));
        struct Restore(Option<usize>);
        impl Drop for Restore {
            fn drop(&mut self) {
                ORIGINAL_ALLOWANCE.with(|v| v.set(self.0));
            }
        }
        let _restore = Restore(previous);
        with_config(self.config, work)
    }
}

type RequestPlan = crate::engine::lidar::plan::RequestPlan;
/// Returns `(plan identity digest, raster side)` for the simple case calibration covers: one
/// complete acquisition, one square crop of 256, 1024, or 2048 cells. `None` for anything else.
/// The digest changes with the source, geometry, resolution, and download `generation`.
fn shape(plan: &RequestPlan, generation: u64) -> Option<([u8; 32], usize)> {
    if !plan.coverage.catalog_complete
        || plan.coverage.acquisitions.len() != 1
        || plan.acquisitions.len() != 1
        || plan.acquisitions[0].is_err()
        || plan.geometry.crops.len() != 1
    {
        return None;
    }
    let (width, height, _) =
        super::super::raster_dimensions(plan.geometry.crops[0], plan.request.dsm_resolution_m)
            .ok()?;
    if width != height || !matches!(width, 256 | 1024 | 2048) {
        return None;
    }
    let acquisition = &plan.coverage.acquisitions[0];
    // Local file identity must change on replacement. Remote plan dependency
    // digests and the captured download generation scope hierarchy selections.
    let local_identity = if plan.acquisitions[0].as_ref().ok()?.is_none() {
        let metadata = std::fs::metadata(&acquisition.ept_url).ok()?;
        Some((
            metadata.len(),
            metadata
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_nanos(),
        ))
    } else {
        None
    };
    let frame = plan.geometry.frame;
    let identity = crate::engine::coverage_cache::stable_digest(&(
        generation,
        &acquisition.id,
        &acquisition.ept_url,
        local_identity,
        (frame.origin_lat, frame.origin_lon, frame.bearing_rad),
        &plan.geometry.rings,
        &plan.geometry.crops,
        plan.request.dsm_resolution_m,
        plan.source_details(),
    ));
    Some((identity, width))
}
/// Density class recorded for this exact plan by `remember_complete`, if any.
pub(crate) fn known_class(plan: &RequestPlan, generation: u64) -> Option<ObservedClass> {
    let (identity, _) = shape(plan, generation)?;
    OBSERVED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(identity)
}
/// Records the density class of a completed build (`accepted` = returns kept). A build in the
/// uncertified middle density, or empty, forgets any earlier class for the plan.
pub(crate) fn remember_complete(plan: &RequestPlan, generation: u64, accepted: u64) {
    let Some((identity, side)) = shape(plan, generation) else {
        return;
    };
    let Some(dense) = density_class(side, accepted) else {
        OBSERVED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .forget(identity);
        return;
    };
    OBSERVED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remember(identity, ObservedClass { side, dense });
}
/// `Some(false)` sparse (at most 1/64 return per cell, nonzero), `Some(true)` dense (2 or more
/// per cell), `None` in between; matches the densities the calibration fixtures certify.
fn density_class(side: usize, accepted: u64) -> Option<bool> {
    let cells = side as u64 * side as u64;
    if accepted > 0 && accepted <= cells / 64 {
        Some(false)
    } else if accepted >= cells.saturating_mul(2) {
        Some(true)
    } else {
        None
    }
}
/// Chooses worker count and backend for decoding `plan` as one of `cohort` jobs sharing `slots`
/// pipeline slots. A fixed (non-`Auto`) backend is returned as configured. Otherwise the result
/// is CPU unless the plan's density class is known and calibration favors another choice;
/// `Auto` in the result means "decide GPU after decode". The estimate is per job.
pub(crate) fn for_plan(
    plan: &RequestPlan,
    generation: u64,
    cohort: usize,
    slots: usize,
) -> PreparationExecution {
    let base = current_config();
    let mut result = PreparationExecution {
        config: base,
        allowance: base.workers,
        estimate: None,
    };
    if base.backend != SurfaceBackend::Auto {
        return result;
    }
    result.config.backend = SurfaceBackend::Cpu;
    let Some(class) = known_class(plan, generation) else {
        // Shape is known before decode, density is not. Keep the actual N
        // pool; only an exact N-worker trial can qualify after decoding.
        if shape(plan, generation).is_some() {
            result.config.backend = SurfaceBackend::Auto;
        }
        return result;
    };
    let Some(decision) = decision_for_class(
        class,
        plan.request.dsm_resolution_m,
        cohort,
        slots,
        base.workers,
    ) else {
        return result;
    };
    result.config.workers = decision.workers;
    // Actual decoded density is revalidated against the original allowance
    // before GPU finishing. It cannot silently switch to another pool size.
    result.config.backend = if decision.backend == SurfaceBackend::Gpu {
        SurfaceBackend::Auto
    } else {
        SurfaceBackend::Cpu
    };
    result.estimate = decision.estimate;
    if let Some(estimate) = &mut result.estimate {
        estimate.seconds /= cohort.max(1) as f64;
        estimate.lower_seconds /= cohort.max(1) as f64;
        estimate.upper_seconds /= cohort.max(1) as f64;
    }
    result
}
/// Looks up the calibrated decision for a known class; `None` when no calibration is loaded.
/// A suspended GPU is hidden by reporting no adapter.
fn decision_for_class(
    class: ObservedClass,
    spacing_m: f64,
    cohort: usize,
    slots: usize,
    allowance: usize,
) -> Option<LidarDecision> {
    let calibration = CALIBRATION.read().unwrap_or_else(|e| e.into_inner());
    let calibration = calibration.as_ref()?;
    let gpu = GPU.read().unwrap_or_else(|e| e.into_inner());
    let cache_root = super::super::super::cache::root();
    let gpu_suspended = GPU_SUSPENDED.load(Ordering::Relaxed)
        || HEALTH.with(|v| v.borrow().as_ref().is_some_and(|health| health.suspended()));
    let work = LidarWorkDescriptor {
        machine: calibration.machine.clone(),
        adapter: if gpu_suspended {
            None
        } else {
            gpu.as_ref().map(|g| g.identity().to_owned())
        },
        side: class.side,
        spacing_m,
        dense: Some(class.dense),
        remaining_jobs: cohort,
        pipeline_slots: slots,
        available_workers: allowance,
        storage_identity: cache_root
            .as_deref()
            .and_then(crate::performance::lidar::storage_identity),
        device_ready: gpu.is_none() || gpu_initialized(),
        session: if cache_root == calibration.cache_root {
            calibration.session
        } else {
            0
        },
    };
    Some(choose(&calibration.probes, &work))
}
/// Whether a single (non-cohort) job for `plan` might be sent to the GPU, so the caller can
/// reserve for it. Considers both density classes when the plan's class is unknown.
pub(crate) fn may_use_isolated_gpu(plan: &RequestPlan, generation: u64) -> bool {
    let base = current_config();
    if base.backend != SurfaceBackend::Auto {
        return false;
    }
    let Some((_, side)) = shape(plan, generation) else {
        return false;
    };
    let known = known_class(plan, generation);
    [false, true]
        .into_iter()
        .filter(|&dense| known.is_none_or(|class| class.dense == dense))
        .any(|dense| {
            decision_for_class(
                ObservedClass { side, dense },
                plan.request.dsm_resolution_m,
                1,
                1,
                base.workers,
            )
            .is_some_and(|decision| isolated_candidate(&decision, base.workers, known.is_some()))
        })
}
/// A GPU decision qualifies for an isolated job only if the class is known or it keeps the full
/// worker allowance; an unknown class must not guess a smaller decode pool.
fn isolated_candidate(decision: &LidarDecision, allowance: usize, known: bool) -> bool {
    decision.backend == SurfaceBackend::Gpu && (known || decision.workers == allowance)
}

pub(crate) fn for_current_plan(plan: &RequestPlan, generation: u64) -> PreparationExecution {
    let (cohort, slots) = BATCH.with(Cell::get);
    for_plan(plan, generation, cohort, slots)
}

/// A six-job trial certifies a homogeneous group, including all six members.
/// Unknown/mixed/tail jobs retain isolated scope; cache hits are excluded.
///
/// Returns the cohort size (6 or 1) to use for each job; `classes` is `None` for cache hits or
/// unknown jobs, and runs are grouped by equal class and spacing.
pub(crate) fn homogeneous_cohorts(classes: &[Option<(ObservedClass, u64)>]) -> Vec<usize> {
    let mut cohorts = vec![1; classes.len()];
    let mut start = 0;
    while start < classes.len() {
        let Some(class) = classes[start] else {
            start += 1;
            continue;
        };
        let mut end = start + 1;
        while end < classes.len() && classes[end] == Some(class) {
            end += 1;
        }
        let complete = (end - start) / 6 * 6;
        cohorts[start..start + complete].fill(6);
        start = end;
    }
    cohorts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::performance::{MachineIdentity, lidar::*};
    fn work() -> LidarWorkDescriptor {
        LidarWorkDescriptor {
            machine: MachineIdentity {
                machine: "execution-test".into(),
                cpu: "cpu".into(),
                workers: 8,
                build: "build".into(),
            },
            adapter: None,
            side: 256,
            spacing_m: 0.9144,
            dense: Some(true),
            remaining_jobs: 1,
            pipeline_slots: 1,
            available_workers: 8,
            storage_identity: Some("volume".into()),
            device_ready: true,
            session: 1,
        }
    }
    fn probe(work: &LidarWorkDescriptor, workers: usize, seconds: f64) -> LidarProbe {
        LidarProbe {
            key: LidarProbeKey {
                machine: work.machine.clone(),
                compiler_version: COMPILER_VERSION,
                fixture_version: FIXTURE_VERSION,
                adapter: None,
                workers,
                side: work.side,
                spacing_m: work.spacing_m,
                dense: true,
                cohort_jobs: 1,
                pipeline_slots: 1,
                storage_identity: work.storage_identity.clone(),
                warm: true,
                session: 1,
            },
            trials: (0..5)
                .map(|_| LidarTrial {
                    cpu_wall_seconds: seconds,
                    gpu_wall_seconds: None,
                    stages: vec![],
                    gpu_stages: vec![],
                    gpu_unavailable_reason: None,
                    correctness_verified: true,
                })
                .collect(),
            measured_at_unix: 1,
            storage: None,
            fixture_checksum: "0".repeat(64),
        }
    }
    #[test]
    fn measured_workers_are_selected_before_whole_path_execution() {
        let work = work();
        let decision = choose(&[probe(&work, 8, 10.0), probe(&work, 1, 4.0)], &work);
        assert_eq!(
            decision.workers, 1,
            "the production configuration must adopt the measured winner before decoding"
        );
        assert!(decision.estimate.unwrap().calibrated);
        let execution = PreparationExecution {
            config: CompileConfig {
                backend: SurfaceBackend::Cpu,
                workers: decision.workers,
            },
            allowance: 8,
            estimate: None,
        };
        execution.run(|| {
            assert_eq!(
                current_config().workers,
                1,
                "the decoder enters the selected configuration"
            );
            assert_eq!(
                original_allowance(),
                8,
                "finishing still checks the strongest admitted CPU baseline"
            );
            let pool_workers =
                install(&AtomicBool::new(false), || Ok(rayon::current_num_threads())).unwrap();
            assert_eq!(pool_workers, 1);
        });
    }
    #[test]
    fn exact_plan_observations_are_bounded_and_do_not_guess_other_plans() {
        let mut plans = ObservedPlans::default();
        for n in 0u16..160 {
            let mut key = [0; 32];
            key[..2].copy_from_slice(&n.to_le_bytes());
            plans.remember(
                key,
                ObservedClass {
                    side: 256,
                    dense: true,
                },
            );
        }
        assert_eq!(plans.0.len(), 128);
        assert!(plans.get([0; 32]).is_none());
        let mut retained = [0; 32];
        retained[..2].copy_from_slice(&159u16.to_le_bytes());
        assert_eq!(
            plans.get(retained),
            Some(ObservedClass {
                side: 256,
                dense: true
            })
        );
        assert!(plans.get([255; 32]).is_none());
    }
    #[test]
    fn unknown_source_class_keeps_cpu_and_has_no_calibrated_eta() {
        let mut work = work();
        let probes = [probe(&work, 8, 10.0), probe(&work, 1, 4.0)];
        work.dense = None;
        let decision = choose(&probes, &work);
        assert_eq!(decision.backend, SurfaceBackend::Cpu);
        assert_eq!(decision.workers, 8);
        assert!(decision.estimate.is_none());
    }
    #[test]
    fn unknown_isolated_gpu_candidate_cannot_guess_a_smaller_decode_pool() {
        let work = work();
        let mut decision = choose(&[probe(&work, 8, 10.0)], &work);
        decision.backend = SurfaceBackend::Gpu;
        assert!(isolated_candidate(&decision, 8, false));
        decision.workers = 1;
        assert!(!isolated_candidate(&decision, 8, false));
        assert!(isolated_candidate(&decision, 8, true));
        decision.backend = SurfaceBackend::Cpu;
        assert!(!isolated_candidate(&decision, 8, true));
    }
    #[test]
    fn homogeneous_six_job_scope_is_kept_for_every_member_and_tail_is_isolated() {
        let dense = Some((
            ObservedClass {
                side: 256,
                dense: true,
            },
            0.9144f64.to_bits(),
        ));
        assert_eq!(homogeneous_cohorts(&[dense; 7]), vec![6, 6, 6, 6, 6, 6, 1]);
        assert_eq!(homogeneous_cohorts(&[None; 6]), vec![1; 6]);
        let sparse = Some((
            ObservedClass {
                side: 256,
                dense: false,
            },
            0.9144f64.to_bits(),
        ));
        assert_eq!(
            homogeneous_cohorts(&[dense, sparse, dense, sparse, dense, sparse]),
            vec![1; 6]
        );
        assert_eq!(
            homogeneous_cohorts(&[dense, dense, None, dense, dense, dense, dense]),
            vec![1; 7]
        );
    }
    #[test]
    fn observed_returns_use_filtered_actual_counts_and_unknown_replaces_stale_class() {
        assert_eq!(density_class(256, 1024), Some(false));
        assert_eq!(density_class(256, 131072), Some(true));
        assert_eq!(density_class(256, 65536), None);
        assert_eq!(density_class(256, 0), None);
        let mut plans = ObservedPlans::default();
        plans.remember(
            [1; 32],
            ObservedClass {
                side: 256,
                dense: true,
            },
        );
        plans.forget([1; 32]);
        assert!(plans.get([1; 32]).is_none());
    }
}
