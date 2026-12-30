use super::*;
fn machine() -> MachineIdentity {
    MachineIdentity {
        machine: "test-machine".into(),
        cpu: "test-cpu".into(),
        workers: 16,
        build: "test-build".into(),
    }
}
fn probe(cpu: f64, gpu: Option<f64>) -> LidarProbe {
    LidarProbe {
        key: LidarProbeKey {
            machine: machine(),
            compiler_version: COMPILER_VERSION,
            fixture_version: FIXTURE_VERSION,
            adapter: Some("test-compute-device".into()),
            workers: 16,
            side: 1024,
            spacing_m: 0.9144,
            dense: true,
            cohort_jobs: 6,
            pipeline_slots: 2,
            storage_identity: Some("test-volume".into()),
            warm: true,
            session: 1,
        },
        trials: (0..5)
            .map(|_| LidarTrial {
                cpu_wall_seconds: cpu,
                gpu_wall_seconds: gpu,
                stages: Vec::new(),
                gpu_stages: Vec::new(),
                gpu_unavailable_reason: None,
                correctness_verified: true,
            })
            .collect(),
        measured_at_unix: 1,
        storage: None,
        fixture_checksum: "0".repeat(64),
    }
}
fn work() -> LidarWorkDescriptor {
    LidarWorkDescriptor {
        machine: machine(),
        adapter: Some("test-compute-device".into()),
        side: 1024,
        spacing_m: 0.9144,
        dense: Some(true),
        remaining_jobs: 6,
        pipeline_slots: 2,
        available_workers: 16,
        storage_identity: Some("test-volume".into()),
        device_ready: true,
        session: 1,
    }
}

#[test]
fn lidar_cpu_gpu_ratio_and_full_path_margin_choose_backend() {
    for (cpu, gpu, expected) in [
        (10.0, 5.0, SurfaceBackend::Gpu),
        (4.0, 5.0, SurfaceBackend::Cpu),
        (10.0, 9.0, SurfaceBackend::Cpu),
        (10.0, 8.0, SurfaceBackend::Gpu),
    ] {
        assert_eq!(
            select_lidar_execution(&[probe(cpu, Some(gpu))], &work()).backend,
            expected
        );
    }
}
#[test]
fn five_complete_paired_trials_are_required() {
    let mut sample = probe(10.0, Some(5.0));
    sample.trials.pop();
    assert_eq!(
        select_lidar_execution(&[sample.clone()], &work()).backend,
        SurfaceBackend::Cpu
    );
    sample.trials.push(LidarTrial {
        gpu_wall_seconds: None,
        ..sample.trials[0].clone()
    });
    assert_eq!(
        select_lidar_execution(&[sample], &work()).backend,
        SurfaceBackend::Cpu
    );
}
#[test]
fn fastest_cpu_is_baseline_instead_of_a_slow_worker_configuration() {
    let slow = probe(10.0, Some(5.0));
    let mut fast = probe(4.0, Some(5.0));
    fast.key.workers = 8;
    let decision = select_lidar_execution(&[slow, fast], &work());
    assert_eq!(decision.backend, SurfaceBackend::Cpu);
    assert_eq!(decision.workers, 8);
}
#[test]
fn noisy_overlapping_ranges_do_not_qualify_gpu() {
    let mut sample = probe(10.0, Some(7.0));
    sample.trials[0].cpu_wall_seconds = 8.0;
    sample.trials[1].gpu_wall_seconds = Some(9.0);
    assert_eq!(
        select_lidar_execution(&[sample], &work()).backend,
        SurfaceBackend::Cpu
    );
}
#[test]
fn hardware_build_worker_and_work_changes_invalidate_matches() {
    let original = probe(10.0, Some(5.0));
    for change in 0..9 {
        let mut request = work();
        match change {
            0 => request.machine.cpu.push_str(" changed"),
            1 => request.machine.build.push_str(" changed"),
            2 => request.adapter = Some("other".into()),
            3 => request.available_workers = 8,
            4 => request.side = 2048,
            5 => request.spacing_m = 1.0,
            6 => request.dense = None,
            7 => request.remaining_jobs = 1,
            _ => request.device_ready = false,
        }
        assert_eq!(
            select_lidar_execution(std::slice::from_ref(&original), &request).backend,
            SurfaceBackend::Cpu
        );
    }
}
#[test]
fn changed_volume_does_not_reuse_io_measurements() {
    let mut request = work();
    request.storage_identity = Some("other-volume".into());
    let decision = select_lidar_execution(&[probe(10.0, Some(5.0))], &request);
    assert_eq!(decision.backend, SurfaceBackend::Cpu);
    assert!(decision.estimate.is_none());
}
#[test]
fn unknown_volume_is_session_only() {
    let mut sample = probe(10.0, Some(5.0));
    sample.key.storage_identity = None;
    let mut request = work();
    request.storage_identity = None;
    assert_eq!(
        select_lidar_execution(std::slice::from_ref(&sample), &request).backend,
        SurfaceBackend::Gpu
    );
    request.session = 2;
    assert!(
        select_lidar_execution(&[sample], &request)
            .estimate
            .is_none()
    );
}
#[test]
fn lidar_records_reject_nonfinite_or_partial_trials() {
    for invalid in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
        let mut sample = probe(invalid, Some(5.0));
        assert!(!sample.valid());
        sample = probe(10.0, Some(invalid));
        assert!(!sample.valid());
    }
    let mut sample = probe(10.0, Some(5.0));
    sample.trials[0].correctness_verified = false;
    assert!(!sample.valid());
    sample = probe(10.0, Some(5.0));
    sample.trials = vec![sample.trials[0].clone(); MAX_TRIALS + 1];
    assert!(!sample.valid());
    sample = probe(10.0, Some(5.0));
    sample.key.fixture_version += 1;
    assert!(!sample.valid());
}
#[test]
fn storage_reopen_never_claims_cold() {
    let scratch = tempfile::tempdir().unwrap();
    let evidence = storage::measure(scratch.path(), &|| false).unwrap();
    assert_eq!(evidence.reads[0].cache_state, CacheState::Unknown);
    assert_eq!(evidence.reads[1].cache_state, CacheState::Warm);
    assert!(!evidence.synced);
    assert!(evidence.valid());
}
#[test]
fn worker_sweeps_clip_to_captured_allowance() {
    assert_eq!(worker_counts(BenchmarkMode::Quick, 6), vec![1, 6]);
    assert_eq!(worker_counts(BenchmarkMode::Extended, 6), vec![1, 4, 6]);
    assert_eq!(
        worker_counts(BenchmarkMode::Extended, 100),
        vec![1, 4, 8, 16, 100]
    );
}
#[test]
fn cpu_scaling_two_slot_evidence_cannot_certify_a_wider_wave() {
    let mut request = work();
    request.pipeline_slots = 4;
    let decision = select_lidar_execution(&[probe(10.0, Some(5.0))], &request);
    assert_eq!(decision.backend, SurfaceBackend::Cpu);
    assert!(decision.estimate.is_none());
}
#[test]
fn production_fixture_reopens_complete_artifacts() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture::Fixture::new(directory.path(), 256, false, &|| false).unwrap();
    let cancel = AtomicBool::new(false);
    let reference = fixture.reference(&cancel, &|| false).unwrap();
    let timings = fixture
        .run(SurfaceBackend::Cpu, 1, 1, &reference, &cancel, &|| false)
        .unwrap();
    assert!(timings.wall_seconds > 0.0);
    assert_eq!(fixture.checksum.len(), 64);
}
#[test]
fn numeric_parity_requires_exact_masks_and_millimeter_elevations() {
    assert!(fixture::numeric_equal(
        &[geometry_nodata(), 100.0],
        &[geometry_nodata(), 100.0005]
    ));
    assert!(!fixture::numeric_equal(&[geometry_nodata()], &[0.0]));
    assert!(!fixture::numeric_equal(&[100.0], &[100.002]));
    assert!(!fixture::numeric_equal(&[f32::NAN], &[f32::NAN]));
}
fn geometry_nodata() -> f32 {
    crate::engine::lidar::geometry::NODATA
}

#[test]
fn five_slow_observations_suspend_gpu_for_batch() {
    let mut health = LidarBatchHealth::default();
    for _ in 0..4 {
        health.observe_lidar_completion(LidarObservation {
            kind: LidarCompletionKind::Gpu,
            wall_seconds: 11.0,
            qualified_cpu_upper_seconds: 10.0,
        });
        assert!(!health.gpu_suspended);
    }
    health.observe_lidar_completion(LidarObservation {
        kind: LidarCompletionKind::Gpu,
        wall_seconds: 11.0,
        qualified_cpu_upper_seconds: 10.0,
    });
    assert!(health.gpu_suspended);
}
#[test]
fn canceled_completion_does_not_turn_into_fallback_evidence() {
    let mut health = LidarBatchHealth::default();
    health.observe_lidar_completion(LidarObservation {
        kind: LidarCompletionKind::Canceled,
        wall_seconds: 0.0,
        qualified_cpu_upper_seconds: 0.0,
    });
    assert!(!health.gpu_suspended);
    health.observe_lidar_completion(LidarObservation {
        kind: LidarCompletionKind::GpuFallback,
        wall_seconds: 5.0,
        qualified_cpu_upper_seconds: 10.0,
    });
    assert!(health.gpu_suspended);
}

#[test]
fn five_observation_median_suspends_a_noisy_slow_gpu() {
    let mut health = LidarBatchHealth::default();
    for wall_seconds in [12.0, 12.0, 12.0, 8.0, 8.0] {
        health.observe_lidar_completion(LidarObservation {
            kind: LidarCompletionKind::Gpu,
            wall_seconds,
            qualified_cpu_upper_seconds: 10.0,
        });
    }
    assert!(health.gpu_suspended);
}

#[test]
fn changed_cpu_allowance_needs_a_complete_baseline_at_that_allowance() {
    let mut sample = probe(10.0, Some(5.0));
    sample.key.workers = 1;
    let mut request = work();
    request.available_workers = 8;
    let decision = select_lidar_execution(&[sample], &request);
    assert_eq!(decision.backend, SurfaceBackend::Cpu);
    assert_eq!(decision.workers, 8);
    assert!(decision.estimate.is_none());
}

#[test]
fn serial_and_two_slot_pipeline_measurements_do_not_mix() {
    let mut request = work();
    request.pipeline_slots = 1;
    assert!(
        select_lidar_execution(&[probe(10.0, Some(5.0))], &request)
            .estimate
            .is_none()
    );
}

#[test]
fn fastest_cpu_trial_across_worker_configurations_bounds_gpu_qualification() {
    let normal = probe(10.0, Some(7.0));
    let mut other = probe(12.0, Some(7.0));
    other.key.workers = 4;
    other.trials[0].cpu_wall_seconds = 4.0;
    assert_eq!(
        select_lidar_execution(&[normal, other], &work()).backend,
        SurfaceBackend::Cpu
    );
}

#[test]
#[ignore = "Runs a real CPU-only LiDAR calibration budget and writes scratch artifacts"]
fn real_lidar_cpu_quick_calibration() {
    let directory = tempfile::tempdir().unwrap();
    let cancel = AtomicBool::new(false);
    let machine = MachineIdentity::current();
    let samples = run_lidar_benchmark(
        LidarBenchmarkRequest {
            mode: BenchmarkMode::Quick,
            budget: Duration::from_secs(30),
            machine: machine.clone(),
            gpu: None,
            cache_path: directory.path().to_path_buf(),
            storage_identity: None,
            measure_cpu: true,
            measure_gpu: false,
            available_workers: machine.workers,
        },
        &cancel,
        &|| false,
        &mut |message, _| eprintln!("{message}"),
    )
    .unwrap();
    assert!(!samples.is_empty());
    assert!(samples.iter().all(LidarProbe::valid));
    assert!(
        samples
            .iter()
            .flat_map(|p| &p.trials)
            .all(|trial| trial.gpu_wall_seconds.is_none())
    );
    eprintln!("{}", serde_json::to_string(&samples).unwrap());
}

#[test]
#[ignore = "Requires an actual GPU; unavailable adapters fail explicitly"]
fn real_lidar_gpu_fixture_reopens_complete_artifacts() {
    let selector = std::env::var("RIDGECAST_LIDAR_ADAPTER").unwrap_or_default();
    let gpu = (if selector.is_empty() {
        GpuEngine::new()
    } else {
        GpuEngine::new_for_adapter(&selector)
    })
    .map(Arc::new)
    .expect("No initialized hardware GPU");
    crate::engine::lidar::surface::runtime::set_gpu(Some(gpu.clone()));
    let cancel = AtomicBool::new(false);
    for (side, dense) in [(256, false), (1024, true), (2048, false)] {
        let directory = tempfile::tempdir().unwrap();
        let fixture = fixture::Fixture::new(directory.path(), side, dense, &|| false).unwrap();
        let reference = fixture.reference(&cancel, &|| false).unwrap();
        let timings = fixture
            .run(SurfaceBackend::Gpu, 16, 1, &reference, &cancel, &|| false)
            .unwrap();
        assert!(timings.wall_seconds > 0.0);
        assert!(timings.stages.iter().any(|s| s.stage
            == Some(crate::engine::lidar::surface::compiler::BuildStage::DispatchReadback)));
        eprintln!(
            "{}; {}x{}; dense={}; {}",
            gpu.identity(),
            side,
            side,
            dense,
            serde_json::to_string(&timings).unwrap()
        );
    }
}

#[test]
fn measurement_budget_excludes_setup_and_stops_after_admitted_interval() {
    let mut budget = MeasurementBudget::timed(Duration::from_secs(30));
    // A fake clock advances during fixture setup; only admitted measured
    // intervals are passed to the budget, so setup cannot exhaust admission.
    let mut clock = Duration::from_secs(900);
    assert!(budget.can_start());
    let admitted = clock;
    clock += Duration::from_secs(29);
    budget.charge(clock - admitted);
    assert!(budget.can_start());
    let admitted = clock;
    clock += Duration::from_secs(5);
    budget.charge(clock - admitted);
    assert!(!budget.can_start());
    assert_eq!(budget.fraction(), 0.99);
}

#[test]
fn desktop_score_uses_only_complete_warm_runs_on_the_matching_volume() {
    let mut sample = probe(0.0, None);
    sample.key.dense = false;
    sample.key.cohort_jobs = 1;
    sample.key.pipeline_slots = 1;
    for (trial, seconds) in sample.trials.iter_mut().zip([5.0, 2.0, 4.0, 1.0, 3.0]) {
        trial.cpu_wall_seconds = seconds;
    }
    let mut first_use = sample.clone();
    first_use.key.warm = false;
    first_use.measured_at_unix += 1;
    let mut incomplete = sample.clone();
    incomplete.trials.pop();
    incomplete.measured_at_unix += 1;
    let samples = [first_use, sample, incomplete];
    assert_eq!(desktop_score(&samples, Some("test-volume")), Some(3.0));
    assert_eq!(desktop_score(&samples, Some("another-volume")), None);
    assert_eq!(
        desktop_score(&[samples[2].clone()], Some("test-volume")),
        None
    );
}

#[test]
fn warm_cpu_selection_uses_five_trials_without_a_ready_gpu() {
    let mut full = probe(6.0, Some(100.0));
    full.key.workers = 8;
    let mut fast = probe(1.0, Some(100.0));
    fast.key.workers = 1;
    let mut startup = full.clone();
    startup.key.warm = false;
    startup.trials.truncate(1);
    startup.trials[0].cpu_wall_seconds = 0.01;
    let mut request = work();
    request.available_workers = 8;
    request.device_ready = false;
    let decision = select_lidar_execution(&[full, fast, startup], &request);
    assert_eq!(decision.backend, SurfaceBackend::Cpu);
    assert_eq!(decision.workers, 1);
    let estimate = decision.estimate.unwrap();
    assert!(estimate.calibrated);
    assert_eq!(estimate.seconds, 1.0);
}
#[test]
fn warm_cpu_selection_never_qualifies_one_first_use_trial() {
    let mut startup = probe(1.0, Some(0.1));
    startup.key.warm = false;
    startup.trials.truncate(1);
    let mut request = work();
    request.device_ready = false;
    let decision = select_lidar_execution(&[startup], &request);
    assert_eq!(decision.backend, SurfaceBackend::Cpu);
    assert_eq!(decision.reason, LidarDecisionReason::InsufficientEvidence);
    assert!(
        decision
            .estimate
            .is_none_or(|estimate| !estimate.calibrated)
    );
}

#[test]
fn partial_warm_cpu_observation_rejects_gpu_without_choosing_unqualified_workers() {
    let full = probe(3.0, Some(2.0));
    let mut partial = probe(1.0, None);
    partial.key.workers = 1;
    partial.trials.truncate(1);
    let decision = select_lidar_execution(&[full, partial], &work());
    assert_eq!(decision.backend, SurfaceBackend::Cpu);
    assert_eq!(decision.workers, 16);
    let estimate = decision.estimate.unwrap();
    assert!(estimate.calibrated);
    assert_eq!(estimate.seconds, 3.0);
}
