use ridgecast_engine::{
    analysis::jobs::CancellationToken,
    headless::simulation::ScenarioArtifact,
    simulation::{
        PowerEvidence, RunStatus,
        limits::Exhaustion,
        medium::ReferencePath,
        prepare,
        profiles::{PacketClass, Role},
        report::{Outcome, SimulationReport, watch_with_snapshot},
        run,
        scenario::{CompanionRetry, DirectSettings, Limits, Observation},
        simulate_reference,
        trace::Decision,
    },
};

fn fixture(radios: u64, power: impl Fn(u64, u64) -> f64) -> ScenarioArtifact {
    let mut input = ScenarioArtifact::example("relay-v1").unwrap();
    let companion = input.scenario.endpoints[0].clone();
    input.scenario.endpoints = (101..101 + radios)
        .map(|id| {
            let mut endpoint = companion.clone();
            endpoint.id = id;
            endpoint
        })
        .collect();
    input.paths = input
        .scenario
        .endpoints
        .iter()
        .flat_map(|tx| {
            let power = &power;
            input
                .scenario
                .endpoints
                .iter()
                .filter(move |rx| rx.id != tx.id)
                .map(move |rx| {
                    ReferencePath::new(
                        tx.id,
                        rx.id,
                        300.,
                        PowerEvidence::Known(power(tx.id, rx.id)),
                    )
                })
        })
        .collect();
    input.scenario.traffic[0].recipients = (102..101 + radios).collect();
    input.scenario.limits = Limits::default();
    input
}

fn evaluate(input: &ScenarioArtifact) -> SimulationReport {
    let prepared = prepare(input.scenario.clone())
        .unwrap()
        .with_reference_paths(input.paths.clone())
        .unwrap();
    run(&prepared, &CancellationToken::new()).unwrap()
}

#[test]
fn simulation_group_repeater_receives_and_forwards_on_its_study_channel() {
    let mut input = fixture(3, |tx, rx| if tx.abs_diff(rx) == 1 { -100. } else { -145. });
    input.scenario.endpoints[0].role = Role::SimpleRepeater;
    input.scenario.endpoints[1].role = Role::SimpleRepeater;
    for (channel, expected) in [(1, Outcome::Timely), (2, Outcome::Missed)] {
        input.scenario.endpoints[1].radio.as_mut().unwrap().channel = channel;
        let report = evaluate(&input);
        assert_eq!(report.recipients[0].delivery, expected);
        assert_eq!(report.recipients[1].delivery, Outcome::Timely);
        assert!(
            report
                .trace
                .iter()
                .any(|row| row.actor == 102 && row.rule == "mc.forward")
        );
    }
}

#[test]
fn simulation_flood_can_block_a_routed_dm_at_its_relay() {
    let mut input = fixture(5, |tx, rx| {
        if matches!(
            (tx, rx),
            (101, 102) | (102, 103) | (103, 102) | (102, 101) | (104, 102) | (104, 105)
        ) {
            -100.
        } else {
            -145.
        }
    });
    input.scenario.ruleset = 2;
    input.scenario.endpoints[1].role = Role::SimpleRepeater;
    let mut flood = input.scenario.traffic[0].clone();
    flood.id = 902;
    flood.source = 104;
    flood.recipients = vec![105];

    let dm = &mut input.scenario.traffic[0];
    dm.packet = PacketClass::Direct;
    dm.recipients = vec![103];
    dm.direct = Some(DirectSettings::MeshCore {
        path: Some(vec![102]),
        retry: CompanionRetry::None,
    });
    let quiet = evaluate(&input);
    assert_eq!(quiet.status, RunStatus::Reached);
    assert_eq!(quiet.recipients[0].delivery, Outcome::Timely);
    assert_eq!(quiet.recipients[0].confirmation, Some(Outcome::Timely));
    assert!(
        quiet
            .trace
            .iter()
            .any(|row| row.actor == 102 && row.message == 901 && row.rule == "mc.direct.consume")
    );

    input.scenario.traffic.push(flood);
    let loaded = evaluate(&input);
    assert_eq!(loaded.status, RunStatus::Reached);
    assert_eq!(loaded.summary.opportunities, 2);
    assert_eq!(loaded.summary.required, 1);
    assert_eq!(loaded.recipients[0].delivery, Outcome::Missed);
    assert_eq!(loaded.recipients[0].confirmation, Some(Outcome::Missed));
    assert_eq!(loaded.recipients[1].delivery, Outcome::Timely);
    assert_eq!(loaded.recipients[1].confirmation, None);
    let at_relay = loaded.nodes[1].reception.unwrap();
    assert_eq!((at_relay.collisions, at_relay.eligible()), (2, 2));
    let evidence = |report: &SimulationReport| {
        report.trace.iter().find_map(|row| {
            if row.message == 901
                && row.actor == 102
                && let Decision::Radio {
                    collision: Some(collision),
                    ..
                } = row.decision
            {
                assert_eq!(row.rule, "receiver.collision");
                assert!(collision.start_us < collision.end_us);
                return Some(collision.interferer);
            }
            None
        })
    };
    assert_eq!(evidence(&loaded), Some(104));
    assert!(
        !loaded
            .trace
            .iter()
            .any(|row| row.actor == 102 && row.message == 901 && row.rule == "mc.direct.consume")
    );
    let prepared = prepare(input.scenario.clone())
        .unwrap()
        .with_reference_paths(input.paths.clone())
        .unwrap();
    let mut streamed = Vec::new();
    let watched = watch_with_snapshot(
        &prepared,
        prepared.radios(),
        &CancellationToken::new(),
        &mut |batch| {
            assert!(batch.events.iter().all(|row| row.at_us <= batch.until_us));
            streamed.extend(batch.events);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(watched, loaded);
    assert!(
        streamed
            .iter()
            .any(|row| row.rule == "receiver.collision" && row.actor == 102)
    );

    input.scenario.limits.trace_rows = 0;
    let fast = evaluate(&input);
    assert!(fast.trace.is_empty());
    assert_eq!(fast.summary, loaded.summary);
    assert_eq!(fast.nodes, loaded.nodes);
    let redacted = loaded.redacted();
    assert!(redacted.trace.iter().any(|row| matches!(row.decision,
        Decision::Radio { collision: Some(collision), .. } if row.actor == 2 && collision.interferer == 4
    )));
}

#[test]
fn simulation_deadline_and_drain_boundary_sweep() {
    let mut input = fixture(
        3,
        |tx, rx| if (tx, rx) == (101, 102) { -100. } else { -145. },
    );
    let mut scheduled = input.scenario.traffic[0].clone();
    scheduled.id += 1;
    scheduled.at_us = 200_000;
    input.scenario.traffic.push(scheduled);
    for seed in 0..32 {
        input.scenario.seed = seed;
        input.scenario.observation = Observation {
            start_us: 200_000,
            end_us: 1_000_000,
            drain_us: 0,
        };
        input.scenario.traffic[1].deadline_us = 900_000;
        let quiet = evaluate(&input);
        assert_eq!(quiet.status, RunStatus::Reached, "seed {seed}");
        assert_eq!(quiet.summary.opportunities, 2, "seed {seed}");
        assert_eq!(quiet.summary.attempts, Some(1), "seed {seed}");
        assert_eq!(quiet.recipients[0].delivery, Outcome::Timely, "seed {seed}");
        assert_eq!(quiet.recipients[1].delivery, Outcome::Missed, "seed {seed}");
        let arrival = quiet.recipients[0].delivered_us.unwrap();

        // Advance from the receive tick through the first tick that counts the
        // delivery. Independently move the deadline across the same boundary.
        for drain_us in [0, 1, 2] {
            input.scenario.observation.end_us = arrival;
            input.scenario.observation.drain_us = drain_us;
            for deadline_us in [arrival - 1, arrival, arrival + 1] {
                input.scenario.traffic[1].deadline_us = deadline_us;
                let report = evaluate(&input);
                let context = format!("seed {seed}, drain {drain_us}, deadline {deadline_us}");
                assert_eq!(report.status, RunStatus::Reached, "{context}");
                assert_eq!(report.observed_until_us, arrival + drain_us, "{context}");
                assert_eq!(report.recipients.len(), 2, "{context}");
                assert!(report.recipients.iter().all(|row| row.message == 902));
                let absent = if deadline_us < arrival + drain_us {
                    Outcome::Missed
                } else {
                    Outcome::Censored
                };
                let expected = if drain_us == 0 {
                    absent
                } else if deadline_us < arrival {
                    Outcome::Late
                } else {
                    Outcome::Timely
                };
                assert_eq!(report.recipients[0].delivery, expected, "{context}");
                assert_eq!(report.recipients[1].delivery, absent, "{context}");
                assert_eq!(
                    report.summary.delivered,
                    u32::from(drain_us > 0),
                    "{context}"
                );
                assert_eq!(
                    report.summary.latency.p95_us,
                    (drain_us > 0).then_some(arrival - 200_000),
                    "{context}"
                );
            }
        }
    }
}

#[test]
fn simulation_full_radio_fanout_accounting() {
    let mut input = fixture(
        64,
        |tx, rx| if tx == 101 && rx <= 133 { -100. } else { -145. },
    );
    let template = input.scenario.traffic[0].clone();
    input.scenario.traffic = (0..64)
        .map(|i| {
            let mut message = template.clone();
            message.id += i;
            message.at_us = i * 200_000;
            message.deadline_us = message.at_us + 150_000;
            message
        })
        .collect();
    input.scenario.observation.end_us = 13_000_000;
    input.scenario.limits.trace_rows = 0;
    let indexed = evaluate(&input);
    input.scenario.limits.trace_rows = 3;
    let prepared = prepare(input.scenario)
        .unwrap()
        .with_reference_paths(input.paths)
        .unwrap();
    let exhaustive = simulate_reference(&prepared, &CancellationToken::new()).unwrap();
    assert_eq!(indexed.status, RunStatus::Reached);
    assert_eq!(exhaustive.status, RunStatus::Reached);
    assert_eq!(indexed.processed_events, exhaustive.processed_events);
    assert_eq!(indexed.summary, exhaustive.summary);
    assert_eq!(indexed.recipients, exhaustive.recipients);
    assert_eq!(indexed.nodes, exhaustive.nodes);
    assert_eq!(indexed.summary.opportunities, 64 * 63);
    assert_eq!(indexed.summary.eligible, 64 * 63);
    assert_eq!(indexed.summary.delivered, 64 * 32);
    assert_eq!(indexed.summary.timely, 64 * 32);
    assert_eq!(indexed.summary.missed, 64 * 31);
    assert_eq!(indexed.summary.attempts, Some(64));
    assert_eq!(indexed.summary.retries, Some(0));
    assert_eq!(indexed.summary.fairness, Some(32. / 63.));
    assert_eq!(indexed.summary.useful_bytes_per_second, Some(16_384. / 13.));
    assert!(indexed.trace.is_empty());
    assert_eq!(exhaustive.trace.len(), 3);
    assert!(exhaustive.trace_truncated);
}

#[test]
fn simulation_maximum_workload_budget_failures_publish_no_partial_results() {
    let mut input = fixture(64, |_, _| -100.);
    let template = input.scenario.traffic[0].clone();
    input.scenario.traffic = (0..4096)
        .map(|i| {
            let mut message = template.clone();
            message.id += i;
            message
        })
        .collect();
    for reason in [
        Exhaustion::Events,
        Exhaustion::PendingEvents,
        Exhaustion::Work,
        Exhaustion::Memory,
    ] {
        let mut limits = Limits::default();
        match reason {
            Exhaustion::Events => limits.events = 1,
            Exhaustion::PendingEvents => limits.pending_events = 1,
            Exhaustion::Work => limits.work_units = 1,
            Exhaustion::Memory => limits.memory_bytes = 1,
            Exhaustion::SameTick => unreachable!(),
        }
        input.scenario.limits = limits;
        let report = evaluate(&input);
        assert_eq!(report.status, RunStatus::Incomplete(reason));
        assert_eq!(report.summary.opportunities, 4096 * 63);
        assert_eq!(report.summary.unknown, 4096 * 63);
        assert_eq!(report.summary.delivery_rate(), None);
        assert_eq!(report.summary.missed, 0);
        assert_eq!(report.summary.attempts, None);
        assert!(report.nodes.is_empty());
        assert!(report.trace.is_empty());
        assert!(report.recipients.is_empty());
    }
}
