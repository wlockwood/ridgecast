use super::*;
use crate::simulation::{
    PowerEvidence, RunStatus, ScenarioV1, medium::ReferencePath, prepare, profiles::tests::mixed,
    run_until,
};
use serde_json::json;

fn core() -> ScenarioV1 {
    let mut s = mixed();
    s.endpoints.truncate(3);
    s.endpoints.remove(1);
    s.traffic.truncate(1);
    s.ruleset = 2;
    s.observation.end_us = 5_000_000;
    s.traffic[0].packet = PacketClass::Direct;
    let mut input = serde_json::to_value(s).unwrap();
    input["traffic"][0]["direct"] = json!({"mesh_core":{"path":[],"retry":"repeat"}});
    serde_json::from_value(input).unwrap()
}

fn run(s: ScenarioV1, links: &[(u64, u64)]) -> RunState<Flood> {
    run_with_paths(s, |tx, rx| {
        (
            300.,
            if links.contains(&(tx, rx)) {
                -100.
            } else {
                -140.
            },
        )
    })
}

fn run_with_paths(s: ScenarioV1, path: impl Fn(u64, u64) -> (f64, f64)) -> RunState<Flood> {
    let until = Tick(s.observation.end_us);
    let input = Arc::new(prepare(s).unwrap());
    let mut paths = vec![];
    for tx in input.radios().endpoints() {
        for rx in input.radios().endpoints() {
            if tx.id == rx.id {
                continue;
            }
            let (range, dbm) = path(tx.id, rx.id);
            paths.push(ReferencePath::new(
                tx.id,
                rx.id,
                range,
                PowerEvidence::Known(dbm),
            ));
        }
    }
    let cancel = CancellationToken::new();
    let mut state = flood_run(
        input.clone(),
        input.radios().with_reference_paths(&paths),
        0,
        &cancel,
    )
    .unwrap();
    assert_eq!(
        run_until(&mut state, until, &cancel),
        Ok(RunStatus::Reached)
    );
    state
}

#[test]
fn simulation_direct_retry_lost_acks() {
    let state = run(core(), &[(1, 3)]);
    let rows = state.model().unwrap().trace();
    let sent = |id| {
        rows.iter()
            .filter(|r| {
                r.actor == id && matches!(r.detail, Detail::Access(AccessDecision::Transmit { .. }))
            })
            .count()
    };
    let rules = |name| {
        rows.iter()
            .filter(|r| matches!(r.detail,Detail::Policy(a) if a.rule==name))
            .count()
    };
    let unique_deliveries = rules("mc.direct.deliver");
    let attempts = sent(1);
    let confirmed = rules("mc.direct.confirm") > 0;
    assert_eq!((unique_deliveries, attempts, confirmed), (1, 2, false));
    assert_eq!(sent(3), 2);
    assert_eq!(rules("mc.direct.timeout"), 1);
}

fn core_route(path: Option<Vec<u8>>, retry: CompanionRetry) -> ScenarioV1 {
    let mut s = core();
    s.traffic[0].direct = Some(DirectSettings::MeshCore { path, retry });
    s.endpoints.push(mixed().endpoints[1].clone());
    s
}

#[test]
fn simulation_direct_retry_core_paths() {
    use CompanionRetry::*;
    for (path, retry, attempts, success, discovery) in [
        (Some(vec![2]), None, 1, true, false),
        (Option::None, None, 1, true, true),
        (Some(vec![9]), None, 1, false, false),
        (Some(vec![9]), Repeat, 2, false, false),
        (Some(vec![9]), Rediscover, 2, true, true),
    ] {
        let state = run(core_route(path, retry), &[(1, 2), (2, 3), (3, 2), (2, 1)]);
        let model = state.model().unwrap();
        let o = model.direct_outcomes()[0];
        assert_eq!(
            (o.attempts, o.confirmed.is_some(), o.delivered.is_some()),
            (attempts, success, success),
            "{retry:?} {:?}",
            model.trace()
        );
        assert_eq!(o.timed_out.is_some(), !success);
        let has = |rule| {
            model
                .trace()
                .iter()
                .any(|r| matches!(r.detail,Detail::Policy(a) if a.rule==rule))
        };
        assert_eq!(has("mc.direct.path_reply"), discovery);
        assert_eq!(has("mc.direct.reciprocal"), discovery);
        if success {
            assert!(has("mc.direct.consume"));
        } else {
            assert!(has("mc.direct.mismatch"));
        }
    }
}

#[test]
fn simulation_direct_retry_first_ack_collision() {
    let mut s = core();
    let mut jammer = s.endpoints[0].clone();
    jammer.id = 4;
    s.endpoints.push(jammer);
    let mut group = mixed().traffic[0].clone();
    group.source = 4;
    group.id = 99;
    group.recipients = vec![1];
    group.at_us = 257_601;
    s.traffic.push(group);
    let state = run(s, &[(1, 3), (3, 1), (4, 1)]);
    let model = state.model().unwrap();
    let o = model.direct_outcomes()[0];
    assert_eq!(o.attempts, 2);
    assert_eq!(o.delivered, Some(Tick(57_601)));
    assert!(o.confirmed.unwrap() > Tick(1_086_000));
    assert_eq!(o.timed_out, None);
    assert!(model.trace().iter().any(|r| r.actor == 1
        && r.frame
            == Some(FrameId {
                tx: 3,
                start: Tick(258_625)
            })
        && matches!(
            r.detail,
            Detail::Radio(ReceptionEvent {
                outcome: Reception::Lost(_),
                ..
            })
        )));
}

#[test]
fn simulation_direct_retry_hash_collision() {
    let mut s = core_route(Some(vec![2]), CompanionRetry::None);
    let mut other = s.endpoints[2].clone();
    other.id = 258;
    s.endpoints.push(other);
    let state = run(s, &[(1, 2), (1, 258)]);
    let claims: Vec<_> = state
        .model()
        .unwrap()
        .trace()
        .iter()
        .filter_map(|r| match r.detail {
            Detail::Policy(a) if a.rule == "mc.direct.consume" => {
                Some((r.actor, a.packet.frame().unwrap().payload_bytes().unwrap()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(claims, [(2, 22), (258, 22)]);
}

#[test]
fn simulation_direct_retry_core_learned() {
    let mut s = core_route(None, CompanionRetry::None);
    let mut second = s.traffic[0].clone();
    second.id = 8;
    second.at_us = 2_000_000;
    second.deadline_us = 4_000_000;
    s.traffic.push(second);
    let state = run(s, &[(1, 2), (2, 3), (3, 2), (2, 1)]);
    let model = state.model().unwrap();
    let paths: Vec<_> = model
        .trace()
        .iter()
        .filter_map(|r| match r.detail {
            Detail::Policy(Action {
                op: Op::Queue(_),
                packet:
                    Packet {
                        header:
                            Header::Direct(Direct {
                                route: Route::Core { path, flood: false },
                                ..
                            }),
                        ..
                    },
                ..
            }) if r.message == 8 && r.actor != 2 => Some((r.actor, path.bytes().to_vec())),
            _ => None,
        })
        .collect();
    assert_eq!(paths, [(1, vec![2]), (3, vec![2])]);
    assert!(
        model
            .direct_outcomes()
            .iter()
            .all(|o| o.attempts == 1 && o.confirmed.is_some())
    );
}

fn mt(next_hop: Option<u8>) -> ScenarioV1 {
    let mut s = mixed();
    s.ruleset = 2;
    s.endpoints.drain(..3);
    let mut destination = s.endpoints[0].clone();
    destination.id = 6;
    s.endpoints.push(destination);
    s.traffic.remove(0);
    s.traffic[0].packet = PacketClass::Direct;
    s.traffic[0].direct = Some(DirectSettings::Meshtastic { next_hop });
    s.traffic[0].recipients = vec![6];
    s.observation.end_us = 25_000_000;
    s
}

#[test]
fn simulation_direct_retry_mt_implicit_is_not_confirmation() {
    for (links, attempts, implicit, explicit, delivered) in [
        (&[(4, 5), (5, 4)][..], 1, true, false, false),
        (&[(4, 6), (6, 4)], 1, false, true, true),
        (&[(4, 6)], 3, false, false, true),
        (&[(4, 5), (5, 4), (5, 6), (6, 5)], 1, true, true, true),
    ] {
        let state = run(mt(None), links);
        let model = state.model().unwrap();
        let o = model.direct_outcomes()[0];
        assert_eq!(
            (
                o.attempts,
                o.implicit.is_some(),
                o.confirmed.is_some(),
                o.delivered.is_some()
            ),
            (attempts, implicit, explicit, delivered),
            "{links:?} {o:?}"
        );
        assert_eq!(o.timed_out.is_some(), !implicit && !explicit);
    }
}

#[test]
fn simulation_direct_retry_mt_stale_next_hop() {
    for (next, expected) in [(9, vec![9, 9, 0]), (4, vec![0]), (5, vec![5]), (0, vec![0])] {
        let state = run(mt(Some(next)), &[(4, 5), (5, 4), (5, 6), (6, 5)]);
        let model = state.model().unwrap();
        let sent: Vec<_> = model
            .trace()
            .iter()
            .filter_map(|r| match r.detail {
                Detail::Policy(Action {
                    op: Op::Queue(_),
                    packet:
                        Packet {
                            header:
                                Header::Direct(Direct {
                                    route: Route::Mt { next, .. },
                                    ..
                                }),
                            ..
                        },
                    ..
                }) if r.actor == 4 => Some(next),
                _ => None,
            })
            .collect();
        assert_eq!(sent, expected);
        let o = model.direct_outcomes()[0];
        assert!(o.confirmed.is_some(), "{next} {o:?}");
    }
}

#[test]
fn simulation_direct_retry_mt_learned() {
    let mut s = mt(None);
    let mut second = s.traffic[0].clone();
    second.id = 9;
    second.at_us = 8_000_000;
    second.deadline_us = 10_000_000;
    s.traffic.push(second);
    let state = run(s, &[(4, 5), (5, 4), (5, 6), (6, 5)]);
    let model = state.model().unwrap();
    assert!(model.trace().iter().any(|r| r.actor == 4
        && r.message == 9
        && matches!(
            r.detail,
            Detail::Policy(Action {
                op: Op::Queue(_),
                packet: Packet {
                    header: Header::Direct(Direct {
                        route: Route::Mt { next: 5, .. },
                        ..
                    }),
                    ..
                },
                ..
            })
        )));
    assert!(
        model
            .direct_outcomes()
            .iter()
            .all(|o| o.confirmed.is_some())
    );
}

#[test]
fn simulation_direct_retry_mt_timer_and_retransmit_size() {
    let state = run(mt(None), &[(4, 6)]);
    let model = state.model().unwrap();
    let waits: Vec<_> = model
        .trace()
        .iter()
        .filter_map(|r| match r.detail {
            Detail::Policy(Action {
                op: Op::Arm(delay, _),
                ..
            }) if r.actor == 4 => Some((r.at.0, delay)),
            _ => None,
        })
        .collect();
    assert_eq!(
        waits,
        [
            (0, 5_172_000),
            (5_172_000, 5_172_000),
            (10_344_000, 5_172_000)
        ]
    );
    let durations: Vec<_> = model
        .trace()
        .iter()
        .filter_map(|r| match r.detail {
            Detail::Access(AccessDecision::Transmit { emission, .. }) if r.actor == 4 => {
                Some((r.attempt.0, emission.end.0 - emission.start.0))
            }
            _ => None,
        })
        .collect();
    assert_eq!(durations, [(0, 56_576), (1, 56_576), (2, 56_576)]);
    assert_eq!(model.direct_outcomes()[0].timed_out, Some(Tick(15_516_000)));
}

#[test]
fn simulation_direct_retry_mt_timer_extends_for_traffic() {
    let mut s = mt(None);
    let mut other = mixed().traffic[1].clone();
    other.source = 6;
    other.id = 18;
    other.at_us = 1_000_000;
    other.deadline_us = 3_000_000;
    other.recipients = vec![4];
    s.traffic.push(other);
    let state = run(s, &[(6, 4)]);
    let model = state.model().unwrap();
    let retry = model
        .trace()
        .iter()
        .find(|r| {
            r.actor == 4
                && matches!(
                    r.detail,
                    Detail::Policy(Action {
                        rule: "mt.direct.retry",
                        ..
                    })
                )
        })
        .unwrap();
    assert_eq!(retry.at, Tick(5_228_000));
}

#[test]
fn simulation_direct_retry_mt_history_eviction() {
    use crate::simulation::profiles::Role;
    use crate::simulation::scenario::Seen;
    let seeded: Vec<_> = (1..=160)
        .map(|i| Seen::Meshtastic {
            sender: 4,
            packet_id: i,
            highest_hop_limit: 3,
        })
        .collect();
    let mut p = meshtastic::Policy::new(6, Role::Client, 1, &seeded);
    let mut deliver = |id, at| {
        let packet = Packet {
            header: Header::Direct(Direct {
                id,
                from: 4,
                to: 6,
                attempt: AttemptId(0),
                body: Body::Data,
                route: Route::Mt {
                    next: 0,
                    relay: 4,
                    left: 3,
                    start: 3,
                },
            }),
            bytes: 4,
            channel: 1,
        };
        p.step(
            ProtocolEvent::Decoded(packet),
            &NodeContext {
                at: Tick(at),
                ..Default::default()
            },
        )
        .into_iter()
        .any(|a| a.op == Op::Deliver)
    };
    // Hits refresh. Time alone does not expire an ID. The reply occupies
    // a separate reverse-sender entry, evicting the next oldest record.
    assert!(!deliver(1, 500_000_000));
    assert!(deliver(2, 501_000_000));
    assert!(!deliver(1, 502_000_000));
}

#[test]
fn simulation_direct_retry_mt_changed_relay_and_role() {
    use crate::simulation::profiles::Role;
    // Initial directed choice is stale. A successful flood fallback
    // changes the preference used by the next local application event.
    for role in [Role::Client, Role::Router] {
        let mut s = mt(Some(9));
        s.endpoints[1].role = role;
        let mut second = s.traffic[0].clone();
        second.id = 99;
        second.at_us = 20_000_000;
        second.deadline_us = 25_000_000;
        second.direct = Some(DirectSettings::Meshtastic { next_hop: None });
        s.traffic.push(second);
        let state = run(s, &[(4, 5), (5, 4), (5, 6), (6, 5)]);
        let model = state.model().unwrap();
        assert!(model.trace().iter().any(|r| r.actor == 4
            && r.message == 99
            && matches!(
                r.detail,
                Detail::Policy(Action {
                    op: Op::Queue(_),
                    packet: Packet {
                        header: Header::Direct(Direct {
                            route: Route::Mt { next: 5, .. },
                            ..
                        }),
                        ..
                    },
                    ..
                })
            )));
        let relay = model
            .trace()
            .iter()
            .find_map(|r| match r.detail {
                Detail::Policy(Action {
                    rule: "mt.direct.fallback_relay",
                    op: Op::Queue(t),
                    ..
                }) if r.actor == 5 => Some(t),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            relay.bounds_us,
            if role == Role::Router {
                [0, 150_000]
            } else {
                [160_000, 2_710_000]
            }
        );
    }
}

#[test]
fn simulation_direct_retry_manifest_bounds() {
    let original = mixed();
    use sha2::{Digest, Sha256};
    let historical: [u8; 32] = Sha256::digest(serde_json::to_vec(&original).unwrap()).into();
    assert_eq!(prepare(original.clone()).unwrap().digest(), historical);
    for endpoint in &original.endpoints {
        let grade = endpoint.direct_capabilities();
        assert!(
            grade.specified
                && grade.implemented
                && grade.fixture_verified
                && !grade.field_evaluated
        );
        assert_ne!(
            endpoint.firmware.direct_digest(),
            endpoint.firmware.digest()
        );
    }
    let v = serde_json::to_value(&original).unwrap();
    assert!(v["traffic"][0].get("direct").is_none());
    assert_eq!(
        prepare(original.clone()).unwrap().digest(),
        prepare(serde_json::from_value(v).unwrap())
            .unwrap()
            .digest()
    );
    let mut wrong = core();
    wrong.ruleset = 1;
    assert!(prepare(wrong).is_err());
    let mut wrong = mt(None);
    wrong.traffic[0].id = u64::from(u32::MAX) + 1;
    assert!(prepare(wrong).is_err());
    let mut wrong = core();
    wrong.traffic[0].direct = Some(DirectSettings::Meshtastic { next_hop: None });
    assert!(prepare(wrong).is_err());
    let mut wrong = core();
    wrong.traffic[0].recipients.push(1);
    assert!(prepare(wrong).is_err());
    let oversized = core_route(Some(vec![3; 64]), CompanionRetry::None);
    assert!(
        serde_json::from_slice::<ScenarioV1>(&serde_json::to_vec(&oversized).unwrap()).is_err()
    );
    assert!(prepare(oversized).is_err());
    let valid = core_route(Some(vec![3; 63]), CompanionRetry::None);
    assert!(prepare(valid).is_ok());
    let direct = core_route(None, CompanionRetry::None);
    let round: ScenarioV1 = serde_json::from_slice(&serde_json::to_vec(&direct).unwrap()).unwrap();
    assert_eq!(round, direct);
    assert_ne!(
        prepare(direct).unwrap().digest(),
        prepare(core_route(Some(vec![]), CompanionRetry::None))
            .unwrap()
            .digest()
    );
}

#[test]
fn simulation_direct_retry_observation_boundary_and_no_rows() {
    for (end, expected) in [(1_086_000, 1), (1_086_001, 1), (1_087_025, 2)] {
        let mut s = core();
        s.observation.end_us = end;
        s.limits.trace_rows = 0;
        let state = run(s, &[(1, 3)]);
        let model = state.model().unwrap();
        assert!(model.trace_truncated() && model.trace().is_empty());
        let outcome = model.direct_outcomes()[0];
        assert_eq!(outcome.attempts, expected);
        assert_eq!(outcome.delivered, Some(Tick(57_601)));
        assert_eq!(outcome.timed_out, None);
        assert_eq!(outcome.confirmed, None);
    }
}

#[test]
fn simulation_direct_retry_full_queue() {
    let mut s = core();
    s.observation.end_us = 1_025;
    let base = s.traffic[0].clone();
    s.traffic = (1..=65)
        .map(|id| crate::simulation::scenario::Message { id, ..base.clone() })
        .collect();
    let state = run(s, &[]);
    let model = state.model().unwrap();
    let refused: Vec<_> = model
        .trace()
        .iter()
        .filter_map(|r| {
            matches!(
                r.detail,
                Detail::Access(AccessDecision::Drop(
                    crate::simulation::access::Reason::Full
                ))
            )
            .then_some(r.message)
        })
        .collect();
    assert_eq!(refused, [65]);
    assert_eq!(model.direct_outcomes()[64].attempts, 0);
}

#[test]
fn simulation_direct_retry_priority_inversion() {
    // A group frame already sensing keeps the radio. A direct request that
    // arrives next outranks a lower-priority group still waiting.
    let mut s = core();
    let mut first = mixed().traffic[0].clone();
    first.id = 10;
    let mut second = first.clone();
    second.id = 11;
    second.at_us = 100;
    s.traffic[0].at_us = 200;
    s.traffic.extend([first, second]);
    s.observation.end_us = 300_000;
    let state = run(s, &[]);
    let emissions: Vec<_> = state
        .model()
        .unwrap()
        .trace()
        .iter()
        .filter_map(|r| {
            matches!(r.detail, Detail::Access(AccessDecision::Transmit { .. })).then_some(r.message)
        })
        .collect();
    assert_eq!(emissions, [10, 7, 11]);
}

#[test]
fn simulation_direct_retry_pressure_core() {
    pressure(core(), 20, 2, (1, 3))
}

#[test]
fn simulation_direct_retry_pressure_mt() {
    pressure(mt(None), 30, 3, (4, 6))
}

fn pressure(mut s: ScenarioV1, count: u64, expected: u8, link: (u64, u64)) {
    let mut base = s.traffic[0].clone();
    if expected == 3 {
        base.payload_bytes = 239;
    }
    s.observation.end_us = 120_000_000;
    s.traffic = (1..=count)
        .map(|id| crate::simulation::scenario::Message { id, ..base.clone() })
        .collect();
    let state = run(s, &[link]);
    let model = state.model().unwrap();
    for o in model.direct_outcomes() {
        assert!(o.timed_out.is_some() && o.confirmed.is_none(), "{o:?}");
        assert_eq!(o.attempts, expected, "{o:?}");
    }
    assert!(!model.trace().iter().any(|r| r.actor == link.0
        && matches!(
            r.detail,
            Detail::Access(AccessDecision::Drop(
                crate::simulation::access::Reason::Full
            ))
        )));
}

#[test]
fn simulation_direct_retry_pressure_refused_origin_preserves_expected_ack() {
    let mut s = core();
    let mut direct = s.traffic[0].clone();
    direct.direct = Some(DirectSettings::MeshCore {
        path: Some(vec![]),
        retry: CompanionRetry::None,
    });
    let group = mixed().traffic[0].clone();
    s.traffic = (1..=65)
        .map(|id| crate::simulation::scenario::Message {
            id,
            ..if id <= 8 || id == 65 {
                direct.clone()
            } else {
                group.clone()
            }
        })
        .collect();
    // The first request alone can reach 3. Delay its ACK through an
    // intentionally long return chain so 1 is listening after the burst.
    for m in &mut s.traffic[1..8] {
        m.direct = Some(DirectSettings::MeshCore {
            path: Some(vec![2]),
            retry: CompanionRetry::None,
        });
    }
    for id in 4..=39 {
        let mut repeater = mixed().endpoints[1].clone();
        repeater.id = id;
        s.endpoints.push(repeater);
    }
    s.observation.end_us = 20_000_000;
    let state = run_with_paths(s, |tx, rx| match (tx, rx) {
        // Decodable but below the busy threshold, so 3 can answer mid-burst.
        (1, 3) => (300., -114.),
        (39, 1) => (21_000_000., -100.),
        _ if tx >= 3 && rx == tx + 1 => (21_000_000., -100.),
        _ => (300., -140.),
    });
    let model = state.model().unwrap();
    let first = model.direct_outcomes()[0];
    assert_eq!(first.attempts, 1);
    assert!(model.trace().iter().any(|r| r.actor == 1
        && r.message == 1
        && matches!(
            r.detail,
            Detail::Radio(ReceptionEvent {
                tx: 39,
                outcome: Reception::Decoded,
                ..
            })
        )));
    assert!(first.confirmed.is_some(), "{first:?}");
    assert_eq!(model.direct_outcomes()[8].attempts, 0);
}

#[test]
fn simulation_direct_retry_mt_duplicate_cannot_cancel_ack() {
    let mut s = mt(None);
    // Destination 6 has an outgoing broadcast in its queue and hears the
    // forwarded request from 5 during the ACK's randomized wait.
    let mut background = mixed().traffic[1].clone();
    background.source = 6;
    background.recipients = vec![5];
    background.id = 53;
    background.at_us = 130_000;
    s.traffic.push(background);
    let state = run(s, &[(4, 5), (4, 6), (5, 6), (6, 4)]);
    let model = state.model().unwrap();
    let rows = model.trace();
    let duplicate = rows
        .iter()
        .find(|r| {
            r.message == 8
                && r.actor == 6
                && matches!(
                    r.detail,
                    Detail::Radio(ReceptionEvent {
                        tx: 5,
                        outcome: Reception::Decoded,
                        ..
                    })
                )
        })
        .unwrap();
    let ack = rows
        .iter()
        .find(|r| {
            r.message == 8
                && r.actor == 6
                && matches!(r.detail, Detail::Access(AccessDecision::Transmit { .. }))
        })
        .unwrap();
    assert_eq!(duplicate.at, Tick(215_202));
    assert!(rows.iter().any(|r| r.actor == 6
        && r.message == 53
        && matches!(r.detail, Detail::Access(AccessDecision::Transmit { .. }))
        && r.at > duplicate.at
        && r.at < ack.at));
    assert!(ack.at < Tick(500_000));
    assert_eq!(model.direct_outcomes()[0].attempts, 1);
    assert!(model.direct_outcomes()[0].confirmed.is_some());
}

#[test]
fn simulation_direct_retry_packet_identity_reaches_access() {
    let original = Direct {
        from: 1,
        to: 3,
        id: 7,
        attempt: AttemptId(0),
        body: Body::Data,
        route: Route::Core {
            flood: false,
            path: Path::default(),
        },
    };
    let draw = |d| {
        Packet {
            header: Header::Direct(d),
            channel: 1,
            bytes: 8,
        }
        .access_index()
    };
    // The contention test in access.rs replays these addresses twice on busy air.
    assert_eq!(draw(original), 1);
    assert_eq!(
        draw(Direct {
            attempt: AttemptId(1),
            ..original
        }),
        257
    );
    assert_eq!(
        draw(Direct {
            body: Body::Ack,
            ..original
        }),
        2
    );
    let mt = |next| {
        draw(Direct {
            route: Route::Mt {
                next,
                relay: 2,
                start: 3,
                left: 2,
            },
            ..original
        })
    };
    assert_ne!(mt(5), mt(0));
}

#[test]
fn simulation_direct_retry_terminal_core_ignores_unrelated_full_queue() {
    let mut s = core();
    s.traffic[0].direct = Some(DirectSettings::MeshCore {
        path: Some(vec![]),
        retry: CompanionRetry::None,
    });
    let group = mixed().traffic[0].clone();
    s.traffic
        .extend((100..164).map(|id| crate::simulation::scenario::Message {
            id,
            at_us: 1_085_999,
            deadline_us: 1_500_000,
            ..group.clone()
        }));
    s.observation.end_us = 1_500_000;
    let state = run(s.clone(), &[(1, 3)]);
    let model = state.model().unwrap();
    let outcome = model.direct_outcomes()[0];
    assert_eq!(outcome.attempts, 1);
    assert_eq!(outcome.timed_out, Some(Tick(1_086_000)));

    // The identical queue really does block a selected retry. Once the
    // next wait ends, the higher-priority retry can use the freed slot.
    s.traffic[0].direct = Some(DirectSettings::MeshCore {
        path: Some(vec![]),
        retry: CompanionRetry::Repeat,
    });
    s.observation.end_us = 3_500_000;
    let retry = run(s, &[(1, 3)]);
    let outcome = retry.model().unwrap().direct_outcomes()[0];
    assert_eq!(outcome.attempts, 2);
    assert_eq!(outcome.timed_out, Some(Tick(3_258_000)));
}

#[test]
fn simulation_direct_retry_terminal_mt_ignores_unrelated_full_queue() {
    let mut s = mt(None);
    // Idle time keeps CW at 3, so each wait is 5,172 ms. Request 8 has
    // already entered its final wait before unrelated traffic starts.
    s.traffic[0].at_us = 60_000_000;
    s.traffic[0].deadline_us = 80_000_000;
    let base = s.traffic[0].clone();
    // Each creation extends existing waits by 56 ms. Space 63 requests
    // by exactly that amount to align their first retries at 79,099,999.
    s.traffic
        .extend((0..63).map(|i| crate::simulation::scenario::Message {
            id: 100 + i,
            at_us: 70_399_999 + i * 56_000,
            ..base.clone()
        }));
    // ID 80 draws a 70 ms origin delay. It fills the last slot, adding
    // the final 56 ms to each wait without starting an emission.
    s.traffic.push(crate::simulation::scenario::Message {
        id: 80,
        at_us: 79_043_998,
        deadline_us: 80_000_000,
        ..mixed().traffic[1].clone()
    });
    s.observation.end_us = 79_100_001;
    let state = run(s, &[(4, 6)]);
    let model = state.model().unwrap();
    let outcome = model.direct_outcomes()[0];
    assert_eq!(outcome.attempts, 3);
    let admitted = model
        .trace()
        .iter()
        .filter(|r| {
            r.actor == 4
                && r.at == Tick(79_099_999)
                && matches!(
                    r.detail,
                    Detail::Policy(Action {
                        op: Op::Queue(_),
                        ..
                    })
                )
        })
        .count();
    assert_eq!(admitted, 63);
    assert_eq!(model.nodes[model.index(4).unwrap()].pending.len(), 64);
    // 60 s idle + 3 × 5,172 ms + 64 × 56 ms of additional local sends.
    assert_eq!(outcome.timed_out, Some(Tick(79_100_000)));
}
