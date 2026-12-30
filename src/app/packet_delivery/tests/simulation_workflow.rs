use super::*;
use crate::app::packet_delivery::{
    reports::Study,
    simulation::{
        FileJob, FrozenCase, GroupStream, Override, PreparedCase, ProjectRun, RadioEnvironment,
        SimulationDraft, SimulationState, roles_for_firmware, run_prepared, run_prepared_trials,
        trace::Cursor,
    },
    traffic_window::show_panel,
    worker::save_study,
};
use ridgecast_engine::{
    graph::models::SystemProfile,
    headless::engine::{Engine, EngineOptions, NetworkAccess},
    simulation::{
        PowerEvidence,
        medium::ReferencePath,
        prepare_run_medium,
        profiles::{Firmware, Role},
        report::Outcome,
        scenario::CompanionRetry,
    },
};
use std::{
    io::{Read, Write},
    time::{Duration, Instant},
};

const SITE: [u32; 4] = [890000001, 890000002, 890000003, 890000004];

fn project() -> MeshNetwork {
    let mut mesh = MeshNetwork::new();
    mesh.frequency_mhz = 911.;
    let system = SystemProfile {
        id: "test".into(),
        tx_power_dbm: 21.76,
        ..Default::default()
    };
    for (i, id) in SITE.into_iter().enumerate() {
        mesh.add_node(NodeProfile {
            id,
            name: format!("Private radio {}", i + 1),
            enabled: true,
            hidden: i == 1,
            lat: 0.25,
            lon: 0.25 + i as f64 * 0.0027,
            system_id: Some(system.id.clone()),
            tx_power_dbm: (i == 1).then_some(14.),
            node_type: if i == 0 || i == 3 {
                NodeType::User
            } else {
                NodeType::Repeater
            },
            ..Default::default()
        });
    }
    mesh.add_system(system);
    mesh
}

pub(super) fn draft() -> SimulationDraft {
    let mut draft = SimulationDraft {
        firmware: Some(Firmware::MeshCore118),
        ..Default::default()
    };
    draft.set_endpoint(true, SITE[0]);
    draft.set_endpoint(false, SITE[3]);
    draft
}

// Deterministic reference matrix for exercising report, UI and worker lifecycle
// independently of terrain availability. The project worker test below uses
// terrain, through the actual production path.
fn capture(
    mesh: &MeshNetwork,
    draft: SimulationDraft,
    cancel: &CancellationToken,
) -> Arc<PreparedCase> {
    let case = FrozenCase::capture(mesh, draft, "Private project".into()).unwrap();
    let paths = SITE
        .into_iter()
        .flat_map(|tx| {
            SITE.into_iter().filter(move |&rx| rx != tx).map(move |rx| {
                let distance = tx.abs_diff(rx);
                let power = if distance == 1 { -100. } else { -145. };
                ReferencePath::new(
                    tx.into(),
                    rx.into(),
                    f64::from(distance) * 300.,
                    PowerEvidence::Known(power),
                )
            })
        })
        .collect::<Vec<_>>();
    let scenario = case
        .scenario(case.draft.seed, case.draft.limits.trace_rows, cancel)
        .unwrap();
    let medium = prepare_run_medium(
        &scenario.radios().with_reference_paths(&paths),
        cancel,
        case.draft.limits,
    )
    .unwrap();
    Arc::new(PreparedCase {
        project: case,
        medium,
        missing_paths: 0,
    })
}

pub(super) fn study(draft: SimulationDraft) -> Study {
    let cancel = CancellationToken::new();
    let seed = draft.seed;
    let trace_rows = draft.limits.trace_rows;
    run_prepared(
        vec![capture(&project(), draft, &cancel)],
        seed,
        trace_rows,
        &cancel,
    )
    .unwrap()
}

#[test]
fn simulation_desktop_trials_replay_the_same_mixed_traffic_seed() {
    let ctx = egui::Context::default();
    let cancel = CancellationToken::new();
    let mesh = project();
    let draft = SimulationDraft {
        direct: true,
        direct_path: Some(vec![SITE[1], SITE[2]]),
        group_stream: Some(GroupStream {
            sender: Some(SITE[2]),
            recipient: Some(SITE[3]),
            offset_ms: 0,
        }),
        ..draft()
    };
    let case = capture(&mesh, draft, &cancel);
    let batch = run_prepared_trials(vec![case.clone(), case], 23, 8192, 3, &cancel).unwrap();
    assert_eq!(
        batch
            .trials
            .iter()
            .map(|trial| trial.seed)
            .collect::<Vec<_>>(),
        [23, 24, 25]
    );
    assert!(batch.runs[0].events.is_empty());
    assert!(
        batch.trials[0].variants[0]
            .summary
            .reception
            .unwrap()
            .collisions
            > 0
    );
    let history = Study::read(serde_json::to_vec(&batch).unwrap().as_slice(), &cancel).unwrap();
    assert_eq!(
        history.trials[1].variants[0].summary,
        batch.trials[1].variants[0].summary
    );

    let mut state = SimulationState::default();
    state.visible = Some(Arc::new(batch));
    let previous = Arc::clone(state.visible.as_ref().unwrap());
    state.cursor.variant = 1;
    state.trial_receiver = Some(2);
    state.inspect_trial(&ctx, &previous, 24, 2);
    wait_for_study(&mut state, &ctx);
    let inspected = state.visible.as_ref().unwrap();
    let run = &inspected.runs[0];
    assert_eq!(run.collision_receiver, Some(2));
    assert!(!run.events.is_empty());
    assert!(
        run.events
            .iter()
            .all(|event| event.actor == 2 && event.collision.is_some())
    );
    assert_eq!(
        run.result.as_ref().unwrap().summary,
        previous.trials[1].variants[1].summary
    );
    assert!(state.cursor.event(run, None).unwrap().collision.is_some());
    state.back_to_trials();
    assert_eq!(state.cursor.variant, 1);
    assert_eq!(state.trial_receiver, Some(2));
    assert!(Arc::ptr_eq(state.visible.as_ref().unwrap(), &previous));

    state.watch_trial(&ctx, &previous, 24);
    assert!(state.live.is_some());
    wait_for_study(&mut state, &ctx);
    let rerun = state.visible.as_ref().unwrap();
    assert_eq!(rerun.seed, 24);
    assert_eq!(
        rerun.runs[0].result.as_ref().unwrap().summary,
        previous.trials[1].variants[0].summary
    );
    assert!(
        rerun.runs[0]
            .events
            .iter()
            .any(|event| event.collision.is_some())
    );
    assert!(Arc::ptr_eq(
        &state.trial_study.as_ref().unwrap().study,
        &previous
    ));

    state.watch_trial(&ctx, &previous, 23);
    state.stop();
    assert_eq!(state.visible.as_ref().unwrap().seed, 24);
    assert!(state.live.is_none());
}

#[test]
fn simulation_desktop_find_collision_and_return_through_results_controls() {
    let ctx = egui::Context::default();
    let cancel = CancellationToken::new();
    let mesh = project();
    let input = SimulationDraft {
        direct: true,
        direct_path: Some(vec![SITE[1], SITE[2]]),
        group_stream: Some(GroupStream {
            sender: Some(SITE[2]),
            recipient: Some(SITE[3]),
            offset_ms: 0,
        }),
        ..draft()
    };
    let case = capture(&mesh, input.clone(), &cancel);
    let mut changed = input.clone();
    changed.overrides.insert(
        SITE[3],
        Override {
            role: Some(Role::SimpleRepeater),
            channel: 1,
        },
    );
    let variant = capture(&mesh, changed, &cancel);
    let study = run_prepared_trials(vec![case, variant], 23, 8192, 2, &cancel).unwrap();
    let mut app = PacketDeliveryState::default();
    app.open_traffic(None, &mesh);
    app.simulation.draft = input;
    let (generation, _) = app.simulation.begin();
    app.simulation.finish(generation, Ok(study));

    let time = std::cell::Cell::new(0.);
    let render = |app: &mut PacketDeliveryState, events| {
        time.set(time.get() + 1. / 60.);
        ctx.run_test_frame(
            egui::RawInput {
                time: Some(time.get()),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(410., 620.),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                let _ = show_panel(ui, app, &mesh, "Private project");
            },
        )
    };
    let click = |app: &mut PacketDeliveryState, matches: &dyn Fn(&str) -> bool| {
        render(app, vec![]);
        let output = render(app, vec![]);
        let pos = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if matches(text.galley.text()) => {
                    let center = text.visual_bounding_rect().center();
                    shape.clip_rect.contains(center).then_some(center)
                }
                _ => None,
            })
            .expect("user-facing action is visible");
        for pressed in [true, false] {
            render(
                app,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
    };
    click(&mut app, &|text| text == "Variant");
    let compared = render(&mut app, vec![]);
    assert!(compared.shapes.iter().any(|shape| matches!(
        &shape.shape, egui::Shape::Text(text) if text.galley.text().starts_with("Variant change · Private radio 4 · role")
    )));
    click(&mut app, &|text| {
        text.starts_with("Inspect collisions at Private radio ") && text.ends_with(" collisions")
    });
    let receiver = app.simulation.trial_receiver.unwrap();
    click(&mut app, &|text| text == "Inspect collisions");
    wait_for_study(&mut app.simulation, &ctx);
    assert_eq!(
        app.simulation.visible.as_ref().unwrap().runs[0].collision_receiver,
        Some(receiver)
    );
    assert!(
        app.traffic_highlight(&mesh)
            .unwrap()
            .0
            .sources
            .iter()
            .any(|&(_, wanted)| !wanted)
    );
    let detail = render(&mut app, vec![]);
    assert!(detail.shapes.iter().any(|shape| matches!(
        &shape.shape, egui::Shape::Text(text) if text.galley.text().starts_with("Direct message · Private radio 1 → Private radio 4")
    )));
    click(&mut app, &|text| text == "Load full message replay");
    wait_for_study(&mut app.simulation, &ctx);
    assert!(
        app.simulation
            .replay
            .as_ref()
            .is_some_and(|replay| replay.events.len() > 1)
    );
    click(&mut app, &|text| text == "Back to trials");
    assert_eq!(app.simulation.cursor.variant, 1);
    assert_eq!(app.simulation.trial_receiver, Some(receiver));
    assert_eq!(app.simulation.visible.as_ref().unwrap().trials.len(), 2);
}

fn wait_for_study(sim: &mut SimulationState, ctx: &egui::Context) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while sim.cancel.is_some() || sim.replay_job.is_some() {
        sim.poll(ctx);
        assert!(Instant::now() < deadline, "{}", sim.status);
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn simulation_desktop_paired_history_and_limits() {
    let cancel = CancellationToken::new();
    let mesh = project();
    let baseline = capture(&mesh, draft(), &cancel);
    let mut variant = draft();
    variant.overrides.insert(
        SITE[2],
        Override {
            role: Some(Role::Companion),
            channel: 1,
        },
    );
    let candidate = capture(&mesh, variant.clone(), &cancel);
    let pair = vec![baseline.clone(), candidate.clone()];
    let run = || run_prepared(pair.clone(), 73, 8192, &cancel).unwrap();
    let result = run();
    assert_eq!(result.seed, 73);
    assert_eq!(result.runs[0].result.as_ref().unwrap().summary.timely, 1);
    assert_eq!(result.runs[1].result.as_ref().unwrap().summary.timely, 0);
    let bytes = serde_json::to_vec(&result).unwrap();
    let loaded = Study::read(bytes.as_slice(), &cancel).unwrap();
    assert!(loaded.local.is_none());
    assert_eq!(loaded.runs[0].index, result.runs[0].index);
    assert!(loaded.runs[0].profiles[0].contains(Firmware::MeshCore118.revision()));
    assert_eq!(bytes, serde_json::to_vec(&run()).unwrap());
    variant.payload += 1;
    variant.end_ms += 1;
    assert_eq!(
        variant.comparison_differences(&baseline.project, &candidate.project.radios),
        ["payload size", "observation and drain"]
    );
    let mut draft = draft();
    draft.limits.events = 1;
    let capped = capture(&mesh, draft, &cancel);
    assert!(
        capped
            .run(0, 8192, None, &cancel)
            .unwrap_err()
            .contains("incomplete")
    );
}

#[test]
fn simulation_desktop_project_roles_and_map_staleness() {
    let mut mesh = project();
    let enabled = mesh.nodes().collect::<Vec<_>>();
    let draft = draft();
    assert_eq!(enabled.len(), 4);
    assert!(draft.network_issues(&mesh, &enabled).is_empty());
    assert_eq!(
        draft
            .radios(&mesh, &enabled)
            .iter()
            .map(|r| r.power)
            .collect::<Vec<_>>(),
        [21.76, 14., 21.76, 21.76]
    );
    let mut state = PacketDeliveryState::default();
    state.open_traffic(Some(SITE[0]), &mesh);
    assert_eq!(state.traffic_endpoints(&mesh), [(SITE[0], true)]);
    state.map_interaction = PacketMapInteraction::PickTrafficRecipient;
    state.pick_traffic_node(false, SITE[3], &mesh);
    assert_eq!(state.active_map_interaction(), PacketMapInteraction::None);
    assert_eq!(
        state.traffic_endpoints(&mesh),
        [(SITE[0], true), (SITE[3], false)]
    );
    let result = study(self::draft());
    let json = serde_json::to_string(&result).unwrap();
    for secret in [
        "890000001",
        "Private radio",
        "Private project",
        "location",
        "channel",
    ] {
        assert!(!json.contains(secret));
    }
    let (generation, _) = state.simulation.begin();
    state.simulation.finish(generation, Ok(result));
    let (highlight, ids) = state.traffic_highlight(&mesh).unwrap();
    assert_eq!(ids, SITE);
    assert_eq!(highlight.delivery_path, [1, 2, 3, 4]);
    assert_eq!(highlight.sources, [(3, true)]);
    mesh.clear_links();
    assert!(state.traffic_highlight(&mesh).is_some());
    let mut node = mesh.get_node(SITE[0]).unwrap().clone();
    node.hidden = true;
    mesh.add_node(node.clone());
    assert!(state.traffic_highlight(&mesh).is_some());
    node.lat += 0.001;
    mesh.add_node(node);
    assert!(state.traffic_highlight(&mesh).is_none());
    assert!(state.simulation.visible.is_some());
    state.reset_for_document();
    assert!(!state.traffic_active());
    assert!(state.simulation.visible.is_none());
}

#[test]
fn simulation_desktop_firmware_scopes_role_overrides() {
    let mesh = project();
    let roles = [
        (
            Firmware::MeshCore118,
            [Role::Companion, Role::SimpleRepeater],
        ),
        (Firmware::Meshtastic2716, [Role::Client, Role::Router]),
    ];
    for ((firmware, available), (other, other_roles)) in
        [(roles[0], roles[1]), (roles[1], roles[0])]
    {
        assert_eq!(roles_for_firmware(firmware), available);
        let mut input = draft();
        input.set_firmware(other);
        input.overrides.insert(
            SITE[0],
            Override {
                role: Some(other_roles[1]),
                channel: 7,
            },
        );
        input.overrides.insert(
            SITE[1],
            Override {
                role: Some(other_roles[0]),
                channel: 0,
            },
        );
        input.set_firmware(other);
        assert_eq!(
            input.role(mesh.get_node(SITE[0]).unwrap()),
            Some(other_roles[1])
        );

        input.set_firmware(firmware);
        assert!(input.overrides[&SITE[0]].role.is_none());
        assert!(!input.overrides.contains_key(&SITE[1]));
        assert_eq!(input.overrides[&SITE[0]].channel, 7);

        // Even a stale role on a relay cannot create a mixed study.
        input.overrides.entry(SITE[1]).or_default().role = Some(other_roles[0]);
        let case = FrozenCase::capture(&mesh, input, "Network".into()).unwrap();
        assert!(case.radios.iter().all(|radio| radio.firmware == firmware));
        assert_eq!(case.radios[0].role, available[0]);
        assert_eq!(case.radios[1].role, available[1]);
        assert_eq!(case.radios[0].channel, 7);
    }
}

#[test]
fn simulation_desktop_repeaters_are_traffic_endpoints() {
    for (firmware, role) in [
        (Firmware::MeshCore118, Role::SimpleRepeater),
        (Firmware::Meshtastic2716, Role::Router),
    ] {
        for direct in [false, true] {
            let mut input = SimulationDraft {
                firmware: Some(firmware),
                direct,
                ..draft()
            };
            input.set_endpoint(true, SITE[1]);
            input.set_endpoint(false, SITE[2]);
            let result = study(input);
            let local = result.local.as_ref().unwrap();
            assert_eq!(local.cases[0].project.radios[1].role, role);
            assert_eq!(local.cases[0].project.radios[2].role, role);
            let recipient = &result.runs[0].result.as_ref().unwrap().messages[0];
            assert_eq!(
                recipient.delivery,
                Outcome::Timely,
                "{firmware:?}, {direct}"
            );
            assert_eq!(recipient.confirmation, direct.then_some(Outcome::Timely));
        }
    }
}

#[test]
fn simulation_desktop_network_replacement_cancels_a_comparison_and_clears_picks() {
    let mut mesh = project();
    let mut sender = mesh.get_node(SITE[0]).unwrap().clone();
    sender.hidden = true;
    mesh.add_node(sender);
    let mut disabled = mesh.get_node(SITE[1]).unwrap().clone();
    disabled.enabled = false;
    mesh.add_node(disabled);
    let mut marker = mesh.get_node(SITE[2]).unwrap().clone();
    marker.node_type = NodeType::Marker;
    mesh.add_node(marker);
    let mut recipient = mesh.get_node(SITE[3]).unwrap().clone();
    recipient.node_type = NodeType::Repeater;
    mesh.add_node(recipient);
    let case = FrozenCase::capture(&mesh, draft(), "Network".into()).unwrap();
    assert_eq!(
        case.radios.iter().map(|r| r.id).collect::<Vec<_>>(),
        [SITE[0], SITE[3]]
    );
    assert_eq!(
        mesh.get_node(SITE[3]).unwrap().node_type,
        NodeType::Repeater
    );

    let mut state = PacketDeliveryState::default();
    state.open_traffic(Some(SITE[0]), &mesh);
    state.map_interaction = PacketMapInteraction::PickTrafficRecipient;
    for id in [SITE[1], SITE[2], 0] {
        state.pick_traffic_node(false, id, &mesh);
        assert!(state.simulation.draft.target.is_none());
        assert_eq!(
            state.active_map_interaction(),
            PacketMapInteraction::PickTrafficRecipient
        );
    }
    state.pick_traffic_node(false, SITE[3], &mesh);
    let old = study(draft());
    state.simulation.baseline = Some(old.local.as_ref().unwrap().cases[0].clone());
    let (generation, token) = state.simulation.begin();
    let (tx, rx) = mpsc::channel();
    state.simulation.rx = Some(rx);
    tx.send((generation, Ok(old))).unwrap();
    state.reset_for_document();
    assert!(token.is_canceled());
    state.open_traffic(None, &mesh);
    state.simulation.poll(&egui::Context::default());
    assert!(state.traffic_endpoints(&mesh).is_empty());
    assert!(state.simulation.visible.is_none() && state.simulation.baseline.is_none());
}

#[test]
fn simulation_desktop_validates_network_limits_and_radio_modes() {
    let mut mesh = project();
    let cancel = CancellationToken::new();
    let capture = |mesh: &MeshNetwork| FrozenCase::capture(mesh, draft(), "Test network".into());
    for i in 1..=60 {
        mesh.add_node(NodeProfile {
            id: i,
            name: format!("Relay {i}"),
            ..Default::default()
        });
    }
    mesh.add_node(NodeProfile {
        id: 61,
        enabled: false,
        ..Default::default()
    });
    mesh.add_node(NodeProfile {
        id: 62,
        node_type: NodeType::Marker,
        ..Default::default()
    });
    let case = capture(&mesh).unwrap();
    assert_eq!(case.nodes.len(), 64);
    assert_eq!(
        case.scenario(0, 1, &cancel)
            .unwrap()
            .scenario()
            .endpoints
            .len(),
        64
    );
    assert!(case.radios.iter().all(|r| ![61, 62].contains(&r.id)));

    mesh.add_node(NodeProfile {
        id: 63,
        ..Default::default()
    });
    assert!(capture(&mesh).err().unwrap().contains("65 or more"));
    mesh.remove_node(63);
    let mut radio = mesh.get_node(SITE[1]).unwrap().clone();
    radio.radio.follow_peer = true;
    mesh.add_node(radio.clone());
    assert!(capture(&mesh).err().unwrap().contains("fixed carrier"));
    radio.radio.follow_peer = false;
    radio.radio.frequency_hz = Some(5_000_000_000);
    mesh.add_node(radio);
    assert!(capture(&mesh).err().unwrap().contains("fixed carrier"));
    let mut mesh = MeshNetwork::new();
    mesh.add_node(NodeProfile {
        id: SITE[0],
        ..Default::default()
    });
    assert!(capture(&mesh).err().unwrap().contains("network has 1"));
}

#[test]
fn simulation_desktop_effective_pairing() {
    let mesh = project();
    let cancel = CancellationToken::new();
    let mut input = draft();
    let base = capture(&mesh, input.clone(), &cancel);
    input.retry = CompanionRetry::None;
    input.interval_ms = 123;
    assert!(
        input
            .comparison_differences(&base.project, &base.project.radios)
            .is_empty()
    );
    input.direct = true;
    let base = capture(&mesh, input.clone(), &cancel);
    input.retry = CompanionRetry::Rediscover;
    assert_eq!(
        input.comparison_differences(&base.project, &base.project.radios),
        ["retry policy"]
    );
    input.retry = base.project.draft.retry;
    input.set_firmware(Firmware::Meshtastic2716);
    assert_eq!(
        input.comparison_differences(&base.project, &base.project.radios),
        ["firmware model"]
    );
    input.set_firmware(Firmware::MeshCore118);
    input.set_endpoint(true, SITE[3]);
    input.set_endpoint(false, SITE[0]);
    assert_eq!(
        input.comparison_differences(&base.project, &base.project.radios),
        ["senders", "recipient"]
    );
}

#[test]
fn simulation_desktop_compare_rerun_and_open_history() {
    let ctx = egui::Context::default();
    let mesh = project();
    let mut state = PacketDeliveryState::default();
    state.open_traffic(None, &mesh);
    state.simulation.draft = draft();
    let (generation, _) = state.simulation.begin();
    let result = study(draft());
    let bytes = serde_json::to_vec(&result).unwrap();
    state.simulation.finish(generation, Ok(result));
    state.simulation.draft.seed = 99;
    let accepted = state.simulation.visible.clone().unwrap();
    state.simulation.rerun(&ctx, &accepted);
    wait_for_study(&mut state.simulation, &ctx);
    assert_eq!(state.simulation.draft.seed, 99);
    assert_eq!(
        serde_json::to_vec(&*state.simulation.visible.clone().unwrap()).unwrap(),
        bytes
    );

    let cancel = CancellationToken::new();
    let history = Study::read(bytes.as_slice(), &cancel).unwrap();
    let (tx, rx) = mpsc::channel();
    state.simulation.file = Some(FileJob { cancel, rx });
    tx.send(Ok(Some(history))).unwrap();
    state.simulation.poll(&ctx);
    assert!(state.simulation.history.as_ref().unwrap().local.is_none());
    assert!(state.simulation.visible.as_ref().unwrap().local.is_some());
    assert!(state.traffic_highlight(&mesh).is_none());
    assert_eq!(state.simulation.draft.seed, 99);
}

#[test]
fn simulation_desktop_failed_workers_keep_the_last_report() {
    let ctx = egui::Context::default();
    let mut sim = SimulationState::default();
    let (generation, _) = sim.begin();
    sim.finish(generation, Ok(study(draft())));
    let accepted = sim.visible.clone().unwrap();
    sim.cursor.row = 1;
    let (generation, _) = sim.begin();
    sim.finish(generation, Err("Simulation incomplete".into()));
    assert_eq!(sim.cursor.row, 1);
    assert!(Arc::ptr_eq(&accepted, sim.visible.as_ref().unwrap()));

    sim.begin();
    let (tx, rx) = mpsc::channel();
    sim.rx = Some(rx);
    drop(tx);
    sim.poll(&ctx);
    assert_eq!(sim.status, "Simulation worker disconnected.");
    assert!(sim.cancel.is_none() && sim.rx.is_none());
    let (tx, rx) = mpsc::channel();
    sim.file = Some(FileJob {
        cancel: CancellationToken::new(),
        rx,
    });
    drop(tx);
    sim.poll(&ctx);
    assert_eq!(sim.status, "Study file worker disconnected.");
    assert!(sim.file.is_none());
    assert!(Arc::ptr_eq(&accepted, sim.visible.as_ref().unwrap()));
    let (_, token) = sim.begin();
    drop(sim);
    assert!(token.is_canceled());
}

#[test]
fn simulation_desktop_export_replaces_atomically_and_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("traffic-study.json");
    std::fs::write(&path, b"previous contents").unwrap();
    let token = CancellationToken::new();
    let failed = save_study(&path, &token, |file| {
        file.write_all(b"partial write")?;
        Err(std::io::Error::other("write failure"))
    });
    assert!(failed.unwrap_err().contains("write failure"));
    assert_eq!(std::fs::read(&path).unwrap(), b"previous contents");

    let study = study(SimulationDraft {
        count: 2,
        interval_ms: 599_999,
        end_ms: 600_000,
        ..draft()
    });
    assert!(
        study.runs[0]
            .events
            .iter()
            .any(|event| event.at == 599_999_000)
    );
    assert_eq!(
        study.runs[0].result.as_ref().unwrap().messages[1].created_us,
        599_999_000
    );
    let bytes = serde_json::to_vec(&study).unwrap();
    save_study(&path, &token, |file| file.write_all(&bytes)).unwrap();
    let history = Study::read(std::fs::File::open(&path).unwrap(), &token).unwrap();
    assert_eq!(history.runs[0].index, study.runs[0].index);
    assert_eq!(serde_json::to_vec(&history).unwrap(), bytes);
    assert!(history.local.is_none());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn simulation_desktop_file_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("traffic-study.json");
    std::fs::write(&path, b"older study").unwrap();
    let token = CancellationToken::new();
    assert!(
        save_study(&path, &token, |file| {
            file.write_all(b"replacement")?;
            token.cancel();
            Ok(())
        })
        .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"older study");
    struct CancelAtRead(CancellationToken);
    impl std::io::Read for CancelAtRead {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            assert!(!self.0.is_canceled());
            self.0.cancel();
            buf[0] = b'{';
            Ok(1)
        }
    }
    let token = CancellationToken::new();
    assert_eq!(
        Study::read(CancelAtRead(token.clone()), &token)
            .err()
            .as_deref(),
        Some("Open canceled.")
    );

    let mut state = PacketDeliveryState::default();
    for reset in [false, true] {
        let token = CancellationToken::new();
        let (tx, rx) = mpsc::channel();
        state.simulation.file = Some(FileJob {
            rx,
            cancel: token.clone(),
        });
        tx.send(Ok(Some(study(draft())))).unwrap();
        if reset {
            state.reset_for_document();
        } else {
            state.simulation.stop();
        }
        state.simulation.poll(&egui::Context::default());
        assert!(token.is_canceled());
        assert!(state.simulation.visible.is_none());
        assert!(state.simulation.history.is_none());
        assert!(state.simulation.file.is_none());
    }
}

#[test]
fn simulation_desktop_history_rejects_invalid_format_and_bounds() {
    let token = CancellationToken::new();
    let study = study(draft());
    let original = serde_json::to_value(&study).unwrap();
    let read = |value: &serde_json::Value| {
        Study::read(serde_json::to_vec(&value).unwrap().as_slice(), &token)
    };
    for (pointer, invalid) in [
        ("/schema", 3.into()),
        ("/runs", serde_json::json!([])),
        ("/runs/0/profiles", serde_json::json!(["R1"])),
        ("/runs/0/result/messages", serde_json::json!([])),
        ("/runs/0/result/messages/0/source", 5.into()),
        (
            "/runs/0/result/messages/0/deadline_us",
            1_200_000_001.into(),
        ),
        ("/runs/0/events/0/actor", 5.into()),
        ("/runs/0/events/0/at", 600_000_001.into()),
        ("/runs/0/events/0/rule", "x".repeat(129).into()),
        ("/runs/0/events/0/message", 0.into()),
    ] {
        let mut bad = original.clone();
        *bad.pointer_mut(pointer).unwrap() = invalid;
        assert!(read(&bad).is_err(), "accepted invalid {pointer}");
    }
    let mut bad = original.clone();
    let events = bad["runs"][0]["events"].as_array_mut().unwrap();
    let later = events
        .iter()
        .position(|row| row["at"].as_u64().unwrap() > 0)
        .unwrap();
    events.swap(0, later);
    assert!(read(&bad).is_err(), "accepted an unsorted timeline");
    let mut bad = original.clone();
    bad["runs"][0]["events"] = vec![original["runs"][0]["events"][0].clone(); 8193].into();
    assert!(read(&bad).is_err(), "accepted more than 8192 events");
    let too_large = std::io::repeat(b' ').take(16 * 1024 * 1024 + 1);
    assert_eq!(
        Study::read(too_large, &token).err().as_deref(),
        Some("Historical study exceeds 16 MiB.")
    );

    let mut legacy = original;
    legacy["schema"] = 1.into();
    let old_run = legacy["runs"][0].as_object_mut().unwrap();
    old_run.remove("result");
    old_run.insert("packets".into(), serde_json::json!(["Message 1"]));
    old_run.insert(
        "metrics".into(),
        serde_json::json!([
            "1/1",
            "No ACK requested",
            "0 / 0",
            "0 / 0",
            "357 ms",
            "357 ms",
            "4",
            "0",
            "R1"
        ]),
    );
    for event in old_run.get_mut("events").unwrap().as_array_mut().unwrap() {
        event.as_object_mut().unwrap().remove("kind");
    }
    assert!(read(&legacy).is_ok());
}

#[test]
fn simulation_desktop_replay_highlights_only_the_selected_reception_interval() {
    let token = CancellationToken::new();
    let study = study(SimulationDraft {
        count: 2,
        ..draft()
    });
    let mut history = serde_json::to_value(&study).unwrap();
    let event = |at: u64, end: Option<u64>, actor: u64, tx: u64, message: u64| {
        serde_json::json!({ "at": at, "signal_end": end, "actor": actor, "tx": tx,
            "message": message, "reason": "Fixture", "rule": "fixture" })
    };
    history["runs"][0]["events"] = serde_json::json!([
        event(1, Some(20), 3, 4, 2),
        event(10, Some(20), 3, 1, 1),
        event(10, Some(20), 3, 2, 2),
        event(10, Some(20), 3, 2, 2),
        event(10, Some(20), 4, 3, 2),
        event(10, Some(21), 3, 4, 2),
        event(10, None, 3, 4, 1),
        event(21, Some(30), 3, 4, 2),
    ]);
    let bytes = serde_json::to_vec(&history).unwrap();
    let loaded = Study::read(bytes.as_slice(), &token).unwrap();
    let run = &loaded.runs[0];
    let mut cursor = Cursor::default();
    assert_eq!(run.index, [vec![1, 6], vec![0, 2, 3, 4, 5, 7]]);
    let highlight = cursor.highlight(run, None).unwrap();
    assert_eq!(highlight.actor, 3);
    assert_eq!(highlight.sources, [(1, true), (2, false)]);
    cursor.row = 1;
    assert_eq!(cursor.highlight(run, None).unwrap().sources, [(4, true)]);
    cursor.packet = 1;
    cursor.row = run.index[1].len();
    assert!(cursor.highlight(run, None).is_none());
}

#[test]
fn simulation_desktop_direct_history_and_targeted_replay() {
    let ctx = egui::Context::default();
    let mut draft = SimulationDraft {
        direct: true,
        retry: CompanionRetry::Rediscover,
        count: 2,
        interval_ms: 400,
        ..draft()
    };
    draft.limits.trace_rows = 1;
    for &id in &SITE[1..=2] {
        draft.overrides.insert(
            id,
            Override {
                role: None,
                channel: 54231,
            },
        );
    }
    let study = study(draft);
    assert!(study.runs[0].truncated);
    let before = &study.runs[0].result.as_ref().unwrap().summary;
    assert!(before.required > 0);
    let json = serde_json::to_string(&study).unwrap();
    assert!(!json.contains("54231"));
    assert!(study.runs[0].settings.contains("MeshCore retry Rediscover"));
    for (radio, alias) in study.runs[0].profiles.iter().zip(["C1", "C2", "C2", "C1"]) {
        assert!(radio.contains(alias));
    }
    let mut state = SimulationState::default();
    state.cursor.packet = 1;
    state.replay_message(&ctx, &study);
    wait_for_study(&mut state, &ctx);
    let replay = state.replay.as_ref().unwrap();
    assert!(!replay.events.is_empty());
    assert!(replay.events[0].at >= 400_000);
    assert_eq!(before.required, 2);
}

#[test]
fn simulation_desktop_setup_and_results_are_reachable_at_compact_and_wide_widths() {
    let mesh = project();
    for width in [330., 410., 749.] {
        let ctx = egui::Context::default();
        let mut state = PacketDeliveryState::default();
        state.open_traffic(Some(SITE[0]), &mesh);
        state.simulation.draft = draft();
        let found =
            |out: &egui::FullOutput, label: &str| {
                out.shapes.iter().any(|shape| matches!(
            &shape.shape, egui::Shape::Text(text) if text.galley.text().starts_with(label)
        ))
            };
        let clock = std::cell::Cell::new(0.);
        let render = |state: &mut PacketDeliveryState, events| {
            clock.set(clock.get() + 1. / 60.);
            ctx.run_test_frame(
                egui::RawInput {
                    time: Some(clock.get()),
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 510.),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let _ = show_panel(ui, state, &mesh, "Private project");
                },
            )
        };
        let setup = render(&mut state, vec![]);
        assert!(found(&setup, "Setup"));
        assert!(found(&setup, "Run trials"));
        assert!(found(&setup, "Watch live"));
        assert!(found(&setup, "Message endpoints"));
        assert!(found(&setup, "Group flood"));
        assert!(found(&setup, "Direct message (DM)"));
        let (generation, _) = state.simulation.begin();
        state.simulation.finish(generation, Ok(study(draft())));
        let results = render(&mut state, vec![]);
        assert!(found(&results, "1 of 1 arrived on time"));
        assert!(found(
            &results,
            "Delivery path · Private radio 1 → Private radio 2 → Private radio 3 → Private radio 4"
        ));
        assert!(found(&results, "Radio event ·"));
        assert!(found(&results, "Compare a change"));
        assert!(found(&results, "Edit traffic"));
        let click = |out: &egui::FullOutput, label: &str| {
            out.shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        Some(text.visual_bounding_rect().center())
                    }
                    _ => None,
                })
                .unwrap()
        };
        let press = |state: &mut PacketDeliveryState, pos| {
            for pressed in [true, false] {
                render(
                    state,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
        };
        press(&mut state, click(&results, "Play events"));
        assert_eq!(state.simulation.cursor.row, 0);
        assert!(
            state
                .traffic_highlight(&mesh)
                .unwrap()
                .0
                .delivery_path
                .is_empty()
        );
        clock.set(clock.get() + 0.55);
        let advancing = render(&mut state, vec![]);
        assert!(state.simulation.cursor.row > 0);
        press(&mut state, click(&advancing, "Pause"));
        let paused_row = state.simulation.cursor.row;
        clock.set(clock.get() + 1.);
        let paused = render(&mut state, vec![]);
        assert_eq!(state.simulation.cursor.row, paused_row);
        press(&mut state, click(&paused, "Resume"));
        let mut finished = render(&mut state, vec![]);
        for _ in 0..100 {
            if found(&finished, "Play events") {
                break;
            }
            clock.set(clock.get() + 0.55);
            finished = render(&mut state, vec![]);
        }
        assert!(found(&finished, "Play events"), "playback stops at the end");
        press(&mut state, click(&finished, "Compare a change"));
        assert!(!state.simulation.results);
        assert!(state.simulation.baseline.is_some());
        let setup = render(&mut state, vec![]);
        assert!(found(&setup, "Run comparison"));
    }
}

#[test]
#[ignore = "manual scale and desktop frame timings, see docs/reference/performance.md"]
fn simulation_desktop_scale_matrix() {
    let mesh = project();
    let ctx = egui::Context::default();
    let mut state = PacketDeliveryState::default();
    state.open_traffic(Some(SITE[0]), &mesh);
    state.simulation.draft = draft();
    state.simulation.begin();
    ridgecast_engine::simulation::benchmarks::simulation_scale_matrix(|| {
        let _ = ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(410., 920.),
                )),
                ..Default::default()
            },
            |ui| {
                let _ = show_panel(ui, &mut state, &mesh, "Scale test");
            },
        );
    });
}

#[test]
fn simulation_desktop_worker_uses_terrain_and_resolved_radio_power() {
    let temp = tempfile::tempdir().unwrap();
    let engine = Engine::new(EngineOptions {
        cache_dir: Some(temp.path().to_owned()),
        access: NetworkAccess::Offline,
        ..Default::default()
    })
    .unwrap();
    let mut cover = engine.land_cover_config();
    cover.enabled = false;
    let mut propagation = engine.propagation();
    propagation.itm_dsm.land_cover_blobs = false;
    let input = ProjectRun {
        mesh: project(),
        draft: draft(),
        baseline: None,
        name: "Private project".into(),
        environment: RadioEnvironment {
            terrain: engine.terrain().clone(),
            land_cover: engine.land_cover().clone(),
            population: engine.population().clone(),
            cover,
            propagation,
        },
    };
    let study = std::thread::spawn(move || {
        input.run_trials_with_progress(&CancellationToken::new(), &mut |_| {})
    })
    .join()
    .unwrap()
    .unwrap();
    let local = &study.local.unwrap().cases[0];
    assert!(local.medium.settings().is_some());
    assert_eq!(local.project.frequency_mhz, 911.);
    assert_eq!(local.project.nodes[0].tx_power_dbm, 21.76);
    assert!(local.medium.path(SITE[0].into(), SITE[3].into()).is_some());
    assert!(local.medium.path(SITE[3].into(), SITE[0].into()).is_some());
    let result = study.runs[0].result.as_ref().unwrap();
    assert_eq!(result.summary.opportunities, 1);
    assert_eq!(result.missing_paths, local.missing_paths);
}
