use super::{RidgeCastServer, ServerOptions};
use crate::params::{
    CreateNetworkParams, ExportCoverageParams, ExportLinksCsvParams, OpenNetworkParams,
    SaveCoverageArtifactParams, SaveNetworkParams,
};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::ErrorData;

#[test]
fn simulation_saved_build_adds_bridge_without_mutating_session() {
    use ridgecast_engine::{
        analysis::alternative::{AlternativeV1, SiteEdit, baseline_digest, preview_apply},
        graph::{models::NodeProfile, routing::MeshNetwork},
        headless::{EngineOptions, NetworkAccess, simulation::ScenarioArtifact},
        network_file::write_network_file,
        simulation::{PowerEvidence, medium::ReferencePath},
    };
    use serde_json::{Value, json};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("synthetic.json");
    let mut mesh = MeshNetwork::new();
    for id in [101, 102, 104] {
        mesh.add_node(NodeProfile {
            id,
            name: format!("local-only {id}"),
            ..Default::default()
        });
    }
    mesh.next_node_id = 105;
    let edit = SiteEdit::Add {
        node: Box::new(NodeProfile {
            id: 9,
            name: "local-only proposal".into(),
            ..Default::default()
        }),
    };
    let mut saved =
        AlternativeV1::new(&mesh, "local-only bridge".into(), vec![edit], &|| false).unwrap();
    saved.id = 7;
    let preview = preview_apply(&mesh, &saved).unwrap();
    assert_eq!(preview.assigned, [(9, 105)]);
    let digest = baseline_digest(&preview.network, &|| false).unwrap();
    mesh.config.alternatives = vec![saved.clone()].into();
    write_network_file(&path, &mesh.to_state()).unwrap();
    let original = std::fs::read(&path).unwrap();
    let server = RidgeCastServer::new(ServerOptions {
        allowed_dirs: vec![root.path().to_owned()],
        engine: EngineOptions {
            access: NetworkAccess::Offline,
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let sessions = &server.state().sessions;
    let session = sessions.open(&path).unwrap();
    let artifact = |name: &str, bridge: Option<u64>, power: Option<f64>| {
        let mut a = ScenarioArtifact::example("relay-v1").unwrap();
        a.scenario
            .endpoints
            .retain(|e| e.id != 103 || bridge.is_some());
        let ids = a
            .scenario
            .endpoints
            .iter()
            .map(|e| e.id)
            .collect::<Vec<_>>();
        let map = |id| if id == 103 { bridge.unwrap() } else { id };
        for e in &mut a.scenario.endpoints {
            e.id = map(e.id);
            e.radio.as_mut().unwrap().tx_power_dbm = power;
        }
        a.paths.clear();
        for &tx in &ids {
            for &rx in &ids {
                let span = tx.abs_diff(rx);
                if span != 0 {
                    a.paths.push(ReferencePath::new(
                        map(tx),
                        map(rx),
                        span as f64 * 300.,
                        PowerEvidence::Known(if span == 1 { -100. } else { -145. }),
                    ));
                }
            }
        }
        let bytes = serde_json::to_vec(&a).unwrap();
        let path = root.path().join(name);
        std::fs::write(&path, &bytes).unwrap();
        json!({"path":path,"sha256":ScenarioArtifact::sha256(&bytes)})
    };
    let before = artifact("before.json", None, Some(14.));
    let after = artifact("after.json", Some(105), Some(14.));
    let params = json!({"scenarios":[before,after],"seeds":[11,22],"detail_cap":200,
        "build_pair":{"session_id":session,"alternative_id":7,"mapping":"enabled_radio_ids",
        "baseline":{"authored_digest":saved.baseline,"artifact_sha256":before["sha256"]},
        "alternative":{"authored_digest":digest,"artifact_sha256":after["sha256"]}}});
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let start = |request: Value| {
        rt.block_on(server.simulate_traffic(Parameters(serde_json::from_value(request).unwrap())))
    };
    let get = |request: Value| {
        rt.block_on(
            server.get_simulation_result(Parameters(serde_json::from_value(request).unwrap())),
        )
        .unwrap()
        .0
    };
    let run = |request| {
        let id = start(request).unwrap().0["job_id"].clone();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let result = get(json!({"job_id":id}));
            if result["state"] != "running" {
                break result;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    let report = run(params.clone());
    assert_eq!(report["state"], "succeeded", "{report}");
    assert!(!report.to_string().contains("local-only"));
    let result = &report["result"];
    assert_eq!(
        result["build_pair"]["alternative"]["authored_digest"],
        json!(digest)
    );
    assert_eq!(
        result["build_pair"]["baseline"]["artifact_sha256"],
        before["sha256"]
    );
    assert_eq!(result["summary"]["paired_delta"], 1.);
    for trial in 0..2 {
        let runs = &result["summary"]["trials"][trial]["runs"];
        assert_eq!(runs[0]["traffic_digest"], runs[1]["traffic_digest"]);
        assert_ne!(runs[0]["propagation_digest"], runs[1]["propagation_digest"]);
        let timer = |variant: usize| {
            let page = get(
                json!({"job_id":report["job_id"],"trace":{"trial":trial,"variant":variant,"offset":0,"limit":100}}),
            );
            page["trace"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["actor"] == 2 && r["rule"] == "mc.forward")
                .unwrap()["decision"]
                .clone()
        };
        assert_eq!(timer(0), timer(1));
    }
    let failed = |request| {
        let report = run(request);
        assert_eq!(report["state"], "failed", "{report}");
        assert!(report.get("result").is_none());
        assert!(!report.to_string().contains("local-only"));
    };
    let mut wrong = params.clone();
    wrong["build_pair"]["alternative"]["authored_digest"] = json!(saved.baseline);
    failed(wrong);
    let mut wrong = params.clone();
    wrong["scenarios"][1] = artifact("proposal.json", Some(9), Some(14.));
    assert!(start(wrong.clone()).is_err());
    wrong["build_pair"]["alternative"]["artifact_sha256"] = wrong["scenarios"][1]["sha256"].clone();
    failed(wrong);
    let mut implicit = params.clone();
    implicit["scenarios"][1] = artifact("implicit.json", Some(105), None);
    implicit["build_pair"]["alternative"]["artifact_sha256"] =
        implicit["scenarios"][1]["sha256"].clone();
    assert!(start(implicit).is_err());
    sessions
        .with(&session, |s| {
            assert!(!s.dirty);
            assert_eq!(s.mesh.node_count(), 3);
            assert_eq!(s.mesh.next_node_id, 105);
            assert_eq!(s.mesh.config.alternatives[0], saved);
        })
        .unwrap();
    sessions
        .with_mut(&session, |s| s.mesh.frequency_mhz += 1.)
        .unwrap();
    failed(params);
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
fn simulation_jobs_validate_replay_page_and_cancel() {
    use ridgecast_engine::headless::{EngineOptions, NetworkAccess, simulation::ScenarioArtifact};
    use serde_json::{Value, json};
    let root = std::env::temp_dir().join(format!("ridgecast_simulation_{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("study.json");
    let server = RidgeCastServer::new(ServerOptions {
        allowed_dirs: vec![root.clone()],
        engine: EngineOptions {
            access: NetworkAccess::Offline,
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let start = |request: Value| {
        rt.block_on(server.simulate_traffic(Parameters(serde_json::from_value(request).unwrap())))
    };
    let get = |request: Value| {
        rt.block_on(
            server.get_simulation_result(Parameters(serde_json::from_value(request).unwrap())),
        )
    };
    let finish = |id: &Value| {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let report = get(json!({"job_id":id})).unwrap().0;
            if report["state"] != "running" {
                break report;
            }
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    let named = json!({"scenario_id":"relay-v1"});
    let write = |artifact: &ScenarioArtifact| {
        let bytes = serde_json::to_vec(artifact).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        json!({"path":path,"sha256":ScenarioArtifact::sha256(&bytes)})
    };
    let mut fixture = ScenarioArtifact::example("relay-v1").unwrap();
    let mut broadcast = fixture.clone();
    {
        use ridgecast_engine::simulation::profiles::{Firmware, PacketClass, Rebroadcast, Role};
        for node in &mut broadcast.scenario.endpoints {
            node.firmware = Firmware::Meshtastic2716;
            node.firmware_digest = node.firmware.digest();
            node.role = Role::Client;
            node.rebroadcast = Some(Rebroadcast::All);
        }
        broadcast.scenario.traffic[0].packet = PacketClass::Broadcast;
        broadcast.scenario.traffic[0].id = u64::from(u32::MAX) + 1;
    }
    assert!(
        extract_err(start(json!({"scenarios":[write(&broadcast)],"seeds":[1]})))
            .message
            .contains("32-bit")
    );
    let old = write(&fixture);
    let mut invalid = fixture.clone();
    invalid.scenario.endpoints[0].firmware_digest = [0; 32];
    let bad = write(&invalid);
    assert!(
        extract_err(start(json!({"scenarios":[old],"seeds":[1]})))
            .message
            .contains("Stale")
    );
    assert!(
        extract_err(start(json!({"scenarios":[bad],"seeds":[1]})))
            .message
            .contains("digest")
    );
    let outside = root.with_extension("json");
    std::fs::write(&outside, b"{}").unwrap();
    let denied = extract_err(start(
        json!({"scenarios":[{"path":outside,"sha256":"0".repeat(64)}],"seeds":[1]}),
    ));
    assert!(denied.message.contains("outside allowed directories"));
    std::fs::remove_file(outside).unwrap();
    assert!(start(json!({"scenarios":[named],"seeds":[1,1]})).is_err());
    assert!(start(json!({"scenarios":[named],"seeds":[1,2],"detail_cap":9000})).is_err());
    fixture.scenario.limits.work_units = 64_000_000;
    let local = write(&fixture);
    let excessive = json!({"scenarios":[local],"seeds":[1,2,3,4,5,6,7,8,9]});
    assert!(extract_err(start(excessive)).message.contains("work"));
    assert!(server.state().jobs.list().unwrap().is_empty());
    let single = start(json!({"scenarios":[named],"seeds":[11]})).unwrap().0;
    let single = finish(&single["job_id"]);
    assert_eq!(single["result"]["complete"], true);
    assert!(single["result"]["trace_id"].is_null());
    assert!(single["result"]["summary"]["paired_delta"].is_null());
    assert_eq!(
        single["result"]["summary"]["trials"][0]["runs"][0]["trace_rows"],
        0
    );
    let run = || {
        let id = start(json!({"scenarios":[local,named],"seeds":[11,22],"detail_cap":5}))
            .unwrap()
            .0["job_id"]
            .clone();
        let report = finish(&id);
        assert_eq!(report["state"], "succeeded", "{report}");
        let summary = &report["result"]["summary"];
        assert_eq!(summary["paired_delta"], 0.);
        let first = &summary["trials"][0]["runs"][0];
        assert!(first.get("trace").is_none());
        assert_eq!(first["trace_truncated"], true);
        let page = |offset, limit| {
            get(json!({"job_id":id,"trace":{"trial":0,"variant":0,"offset":offset,"limit":limit}}))
        };
        assert!(page(0, 101).is_err());
        let result = page(0, 3).unwrap().0;
        let trace = &result["trace"];
        assert_eq!(trace["rows"].as_array().unwrap().len(), 3);
        assert_eq!(trace["next_offset"], 3);
        assert_eq!(trace["rows"][0]["actor"], 1);
        assert_eq!(trace["rows"][0]["message"], 1);
        assert!(page(3, 3).unwrap().0["trace"]["next_offset"].is_null());
        (summary.clone(), trace.clone())
    };
    assert_eq!(run(), run());
    let mut capped = fixture.clone();
    capped.scenario.limits.events = 1;
    let id = start(json!({"scenarios":[write(&capped),named],"seeds":[1],"detail_cap":5}))
        .unwrap()
        .0["job_id"]
        .clone();
    let incomplete = finish(&id);
    assert_eq!(incomplete["result"]["complete"], false);
    assert!(incomplete["result"]["trace_id"].is_null());
    assert!(incomplete["result"]["summary"]["paired_delta"].is_null());
    let template = fixture.scenario.traffic[0].clone();
    fixture.scenario.traffic = (1..=2048)
        .map(|id| {
            let mut m = template.clone();
            m.id = id;
            m.at_us = id * 100;
            m
        })
        .collect();
    let id = start(json!({"scenarios":[write(&fixture)],"seeds":[1,2,3,4,5,6,7,8]}))
        .unwrap()
        .0["job_id"]
        .clone();
    let stopped = rt
        .block_on(server.cancel_job(Parameters(crate::params::JobParams {
            job_id: id.as_str().unwrap().into(),
        })))
        .unwrap();
    assert_eq!(stopped.0["was_running"], true);
    let cancelled = finish(&id);
    assert_eq!(cancelled["state"], "cancelled");
    assert!(cancelled.get("result").is_none());
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn coverage_export_renders_single_and_multi_node_results_offline() {
    use ridgecast_engine::{
        analysis::fixtures::service_report_network,
        headless::{
            CoverageRequest, CoverageTransmitter, EngineOptions, JobContext, JobId, JobState,
            NetworkAccess,
            coverage::run_artifact,
            link::default_receiver,
            network::{NodePatch, update_node},
        },
        jobs::{CoverageAlgorithm, CoverageMergeMode},
    };
    use serde_json::{Value, json};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let server = RidgeCastServer::new(ServerOptions {
        allowed_dirs: vec![root.to_owned()],
        engine: EngineOptions {
            access: NetworkAccess::Offline,
            cache_dir: Some(root.join("cache")),
            workspace: Some(root.to_owned()),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let state = server.state();
    let session_id = state.sessions.create(None).unwrap();
    state
        .sessions
        .with_mut(&session_id, |session| {
            service_report_network(session, &state.engine);
            for (id, name, lon) in [(3, "West Ridge", -78.752), (7, "East Peak", -78.748)] {
                update_node(
                    session,
                    id,
                    &NodePatch {
                        name: Some(name.into()),
                        lon: Some(lon),
                        ..Default::default()
                    },
                )
                .unwrap();
            }
        })
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let export = |id: &str, stem: &str| {
        let params = json!({
            "coverage_id": id, "output_dir": root, "base_filename": stem,
            "png": true, "html": true, "kmz": true, "image_size": 512,
        });
        let result = runtime
            .block_on(server.export_coverage(Parameters(serde_json::from_value(params).unwrap())))
            .unwrap()
            .0;
        assert_eq!(result["created_files"].as_array().unwrap().len(), 3);
        assert!(root.join(format!("{stem}_coverage_map.png")).is_file());
        assert!(root.join(format!("{stem}_coverage_map.kmz")).is_file());
        assert!(!root.join(format!("{stem}_coverage.geojson")).exists());
        let page = std::fs::read_to_string(root.join(format!("{stem}_coverage_map.html"))).unwrap();
        let data = page
            .split_once("\nconst DATA = ")
            .unwrap()
            .1
            .split_once(";\n")
            .unwrap()
            .0;
        (result, serde_json::from_str::<Value>(data).unwrap(), page)
    };
    let mut ids = Vec::new();
    for (stem, nodes, names) in [
        (
            "single",
            vec![CoverageTransmitter::Node(7)],
            vec!["East Peak"],
        ),
        (
            "selected",
            vec![CoverageTransmitter::Node(3), CoverageTransmitter::Node(7)],
            vec!["West Ridge", "East Peak"],
        ),
        ("multi", Vec::new(), vec!["West Ridge", "East Peak"]),
    ] {
        let mut request = CoverageRequest::new(default_receiver());
        request.transmitters = nodes;
        request.range_m = 1000.0;
        request.resolution_m = 100.0;
        request.algorithm = CoverageAlgorithm::VertexGrid;
        request.merge_mode = CoverageMergeMode::BestUnit;
        let (_, coverage) = state
            .sessions
            .with(&session_id, |session| {
                run_artifact(
                    &state.engine,
                    session,
                    &request,
                    &JobContext::standalone("coverage", stem),
                )
            })
            .unwrap()
            .unwrap();
        let id = state.coverage.store(coverage).unwrap();
        let (_, data, page) = export(id.as_str(), stem);
        assert_eq!(data["basemap"], false);
        let markers: Vec<_> = data["sites"]
            .as_array()
            .unwrap()
            .iter()
            .map(|site| site["name"].as_str().unwrap())
            .collect();
        assert_eq!(markers, names);
        assert!(
            data["siteLegend"][0]["label"]
                .as_str()
                .unwrap()
                .starts_with("Good")
        );
        let serialized_layers = page
            .split_once("\nDATA.layers = ")
            .unwrap()
            .1
            .split_once(";\n")
            .unwrap()
            .0;
        let layers = serde_json::from_str::<Vec<Value>>(serialized_layers).unwrap();
        let layer_names: Vec<_> = layers
            .iter()
            .map(|layer| layer["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            layer_names,
            [&["Combined coverage"][..], names.as_slice()].concat()
        );
        ids.push(id);
    }
    state
        .sessions
        .with_mut(&session_id, |session| {
            update_node(
                session,
                7,
                &NodePatch {
                    lon: Some(-70.0),
                    ..Default::default()
                },
            )
            .unwrap();
        })
        .unwrap();
    let (_, data, _) = export(ids[0].as_str(), "historical");
    assert_eq!(data["sites"][0]["name"], "East Peak");
    assert_eq!(data["sites"][0]["lon"], -78.748);
    let artifact = state.coverage.get(&ids[2]).unwrap();
    let archive = root.join("multi.rccov");
    let control = ridgecast_engine::export_job::ExportControl::default();
    ridgecast_engine::headless::coverage_archive::save(&archive, &artifact, false, &control)
        .unwrap();
    let restored = ridgecast_engine::headless::coverage_archive::load(&archive, &control).unwrap();
    let restored = state.coverage.store(restored).unwrap();
    let args = json!({
        "coverage_id": restored.as_str(), "output_dir": root, "base_filename": "restored",
        "html": true, "site_layers": ["East Peak"], "image_size": 512,
    });
    runtime
        .block_on(server.export_coverage(Parameters(serde_json::from_value(args).unwrap())))
        .unwrap();
    let page = std::fs::read_to_string(root.join("restored_coverage_map.html")).unwrap();
    let layers = page
        .split_once("\nDATA.layers = ")
        .unwrap()
        .1
        .split_once(";\n")
        .unwrap()
        .0;
    let layers: Vec<Value> = serde_json::from_str(layers).unwrap();
    assert_eq!(layers.len(), 2);
    assert_eq!(layers[1]["name"], "East Peak");

    // Restore the second radio to the fixture's terrain before exercising the public job.
    state
        .sessions
        .with_mut(&session_id, |session| {
            update_node(
                session,
                7,
                &NodePatch {
                    lon: Some(-78.748),
                    ..Default::default()
                },
            )
            .unwrap();
        })
        .unwrap();
    let job = json!({
        "session_id": session_id.as_str(), "nodes": ["3", "7"],
        "algorithm": "vertex_grid", "merge_modes": ["all"], "unique_target": "7",
        "range_m": 1000, "resolution_m": 100, "cell_budget": 10000,
    });
    let started = runtime
        .block_on(server.start_coverage(Parameters(serde_json::from_value(job).unwrap())))
        .unwrap()
        .0;
    let id = JobId::from_client_string(started["job_id"].as_str().unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let result = loop {
        match state.jobs.report(&id).unwrap().state {
            JobState::Succeeded { result } => break result,
            JobState::Running { .. } => {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            state => panic!("{state:?}"),
        }
    };
    let views = result["results"].as_array().unwrap();
    assert_eq!(views.len(), 4);
    for (view, mode) in views
        .iter()
        .zip(["max_margin", "best_unit", "redundancy", "unique"])
    {
        assert_eq!(view["mode"], mode);
        assert_eq!(view["resolution_m"], 100.0);
        let handle = ridgecast_engine::headless::CoverageId::from_client_string(
            view["coverage_id"].as_str().unwrap(),
        );
        assert!(state.coverage.get(&handle).is_ok(), "{mode}");
    }
}

#[test]
fn coverage_export_rejects_linked_final_targets_before_loading_artifact() {
    let root =
        std::env::temp_dir().join(format!("ridgecast_export_targets_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let allowed = root.join("allowed");
    let outside = root.join("outside");
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let server = RidgeCastServer::new(ServerOptions {
        allowed_dirs: vec![allowed.clone()],
        engine: ridgecast_engine::headless::EngineOptions {
            access: ridgecast_engine::headless::NetworkAccess::Offline,
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for (suffix, extension) in [
        ("coverage", "geojson"),
        ("coverage", "tif"),
        ("coverage", "tfw"),
        ("coverage_map", "png"),
        ("coverage_map", "jpg"),
        ("coverage_map", "kmz"),
        ("coverage_map", "html"),
    ] {
        let target = outside.join(format!("sentinel.{extension}"));
        std::fs::write(&target, b"outside sentinel").unwrap();
        let link = allowed.join(format!("cov_{suffix}.{extension}"));
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &link);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &link);
        if let Err(error) = linked {
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            continue;
        }
        let error = extract_err(runtime.block_on(server.export_coverage(Parameters(
            ExportCoverageParams {
                coverage_id: "missing-artifact".into(),
                output_dir: allowed.to_string_lossy().into(),
                base_filename: "cov".into(),
                geojson: Some(true),
                geotiff: Some(true),
                geotiff_mode: None,
                png: Some(true),
                jpeg: Some(true),
                kmz: Some(true),
                html: Some(true),
                basemap: None,
                opacity: None,
                image_size: None,
                title: None,
                include_links: None,
                site_layers: None,
                overwrite: Some(true),
            },
        ))));
        assert!(
            error.message.contains("outside allowed directories"),
            "{extension}: {}",
            error.message
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"outside sentinel");
        std::fs::remove_file(link).unwrap();
    }
    std::fs::remove_dir_all(root).unwrap();
}

fn extract_err<T>(res: Result<T, ErrorData>) -> ErrorData {
    match res {
        Err(e) => e,
        Ok(_) => panic!("expected ErrorData, got Ok"),
    }
}

#[test]
fn server_enforces_path_containment_and_extensions() {
    let temp_dir = std::env::temp_dir().join(format!("ridgecast_srv_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_dir);
    let allowed = temp_dir.join("allowed");
    let forbidden = temp_dir.join("forbidden");
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::create_dir_all(&forbidden).unwrap();

    let server = RidgeCastServer::new(ServerOptions {
        allowed_dirs: vec![allowed.clone()],
        engine: ridgecast_engine::headless::EngineOptions {
            access: ridgecast_engine::headless::NetworkAccess::Offline,
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        // Check server_capabilities reports allowed_directories
        let caps = server.server_capabilities().await.unwrap();
        let caps_obj = caps.0.as_object().unwrap();
        let reported_dirs = caps_obj
            .get("allowed_directories")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(reported_dirs.len(), 1);

        // 1. open_network rejecting forbidden directory
        let bad_file = forbidden.join("test.json");
        std::fs::write(&bad_file, "{}").unwrap();
        let err = extract_err(
            server
                .open_network(Parameters(OpenNetworkParams {
                    path: bad_file.to_string_lossy().to_string(),
                }))
                .await,
        );
        assert!(
            err.message.contains("outside allowed directories"),
            "{}",
            err.message
        );

        // 2. open_network rejecting invalid extension
        let bad_ext_file = allowed.join("test.csv");
        std::fs::write(&bad_ext_file, "a,b,c").unwrap();
        let err = extract_err(
            server
                .open_network(Parameters(OpenNetworkParams {
                    path: bad_ext_file.to_string_lossy().to_string(),
                }))
                .await,
        );
        assert!(err.message.contains("extension"), "{}", err.message);

        // 3. save_network rejecting wrong extension
        let bad_ext = allowed.join("evil.bat");
        let err = extract_err(
            server
                .save_network(Parameters(SaveNetworkParams {
                    session_id: "s1".to_string(),
                    path: bad_ext.to_string_lossy().to_string(),
                    overwrite: None,
                }))
                .await,
        );
        assert!(err.message.contains("extension"), "{}", err.message);

        // 4. export_links_csv rejecting non-csv
        let bad_csv = allowed.join("evil.exe");
        let err = extract_err(
            server
                .export_links_csv(Parameters(ExportLinksCsvParams {
                    session_id: "s1".to_string(),
                    path: bad_csv.to_string_lossy().to_string(),
                    overwrite: None,
                }))
                .await,
        );
        assert!(err.message.contains("extension"), "{}", err.message);

        // 5. device paths rejected outright
        let err = extract_err(
            server
                .open_network(Parameters(OpenNetworkParams {
                    path: r"\\host\share\net.json".to_string(),
                }))
                .await,
        );
        assert!(err.message.contains("network paths"), "{}", err.message);

        // 6. coverage artifact extension allowlist
        let err = extract_err(
            server
                .save_coverage_artifact(Parameters(SaveCoverageArtifactParams {
                    coverage_id: "cov1".to_string(),
                    path: allowed.join("out.json").to_string_lossy().to_string(),
                    overwrite: None,
                }))
                .await,
        );
        assert!(err.message.contains("extension"), "{}", err.message);

        // 7. create_network + save_network in allowed folder succeeds
        let create_res = server
            .create_network(Parameters(CreateNetworkParams {
                frequency_mhz: Some(915.0),
            }))
            .await
            .unwrap();
        let session_id = create_res.0["session_id"].as_str().unwrap().to_string();

        let save_target = allowed.join("saved_mesh.json");
        let save_res = server
            .save_network(Parameters(SaveNetworkParams {
                session_id: session_id.clone(),
                path: save_target.to_string_lossy().to_string(),
                overwrite: Some(true),
            }))
            .await
            .unwrap();
        assert_eq!(save_res.0["format"], "json");

        // 8. open_network on the saved file in allowed folder succeeds
        let open_res = server
            .open_network(Parameters(OpenNetworkParams {
                path: save_target.to_string_lossy().to_string(),
            }))
            .await
            .unwrap();
        assert!(open_res.0["session_id"].is_string());
    });

    drop(rt);
    drop(server);
    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn workspace_offline_setting_cannot_be_undone_by_a_client() {
    let root = std::env::temp_dir().join(format!("ridgecast-mcp-offline-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let config = ridgecast_engine::engine::terrain::TerrainManagerConfig {
        downloads_offline: true,
        ..Default::default()
    };
    std::fs::write(
        root.join("terrain_config.json"),
        serde_json::to_vec(&config).unwrap(),
    )
    .unwrap();
    let server = RidgeCastServer::new(ServerOptions {
        engine: ridgecast_engine::headless::EngineOptions {
            workspace: Some(root.clone()),
            cache_dir: Some(root.join("cache")),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let engine = &server.state().engine;
    assert!(engine.offline_is_locked());
    engine.set_offline(false);
    assert!(engine.is_offline());
    drop(server);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn service_readiness_rejects_invalid_jobs_before_launch() {
    use ridgecast_engine::graph::models::{NodeProfile, NodeType};
    let cache = std::env::temp_dir().join(format!("ridgecast_readiness_{}", std::process::id()));
    let server = RidgeCastServer::new(ServerOptions {
        engine: ridgecast_engine::headless::EngineOptions {
            access: ridgecast_engine::headless::NetworkAccess::Offline,
            cache_dir: Some(cache.clone()),
            workspace: Some(cache),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let sessions = &server.state().sessions;
    let id = sessions.create(None).unwrap();
    sessions
        .with_mut(&id, |session| {
            for n in [3, 7, 9, 11] {
                let mut node = NodeProfile {
                    id: n,
                    enabled: n != 9,
                    is_backbone: n == 3,
                    ..Default::default()
                };
                if n == 11 {
                    node.node_type = NodeType::Marker;
                }
                session.mesh.add_node(node);
            }
            session.mesh.links_inputs = Some("complete with no links".into());
        })
        .unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for (fields, expected) in [
        (
            serde_json::json!({"analysis":"rank_candidates","candidates":["7","7"]}),
            "unique",
        ),
        (
            serde_json::json!({"analysis":"rank_candidates","candidates":["3"]}),
            "hub",
        ),
        (
            serde_json::json!({"analysis":"rank_candidates","candidates":["11"]}),
            "marker",
        ),
        (
            serde_json::json!({"analysis":"facility_service","failed_node":"9"}),
            "disabled",
        ),
        (
            serde_json::json!({"analysis":"node_failure","failed_node":"11"}),
            "marker",
        ),
    ] {
        let mut params = fields;
        params["session_id"] = serde_json::json!(id.as_str());
        let error =
            extract_err(rt.block_on(
                server.analyze_network(Parameters(serde_json::from_value(params).unwrap())),
            ));
        assert!(error.message.contains(expected), "{}", error.message);
    }
    let params = serde_json::json!({"session_id":id.as_str(),"analysis":"backbone_connectivity"});
    let report = rt
        .block_on(server.analyze_network(Parameters(serde_json::from_value(params).unwrap())))
        .unwrap();
    assert_eq!(report.0["nodes_analyzed"], 2);
    sessions
        .with_mut(&id, |session| {
            use ridgecast_engine::headless::network::{NodePatch, update_node};
            update_node(
                session,
                7,
                &NodePatch {
                    lon: Some(0.001),
                    ..Default::default()
                },
            )
            .unwrap();
        })
        .unwrap();
    let params = serde_json::json!({"session_id":id.as_str(),"analysis":"backbone_connectivity"});
    let error = extract_err(
        rt.block_on(server.analyze_network(Parameters(serde_json::from_value(params).unwrap()))),
    );
    assert!(error.message.contains("solve_links"), "{}", error.message);
}

#[test]
fn coverage_archive_preserves_partial_service_report() {
    use ridgecast_engine::{
        analysis::fixtures::*,
        headless::{EngineOptions, JobId, JobState, NetworkAccess},
    };
    use serde_json::{Value, json};
    let temp = tempfile::tempdir().unwrap();
    let cache = temp.path().to_owned();
    let path = cache.join("service.rccov").to_string_lossy().into_owned();
    let server = RidgeCastServer::new(ServerOptions {
        allowed_dirs: vec![cache.clone()],
        engine: EngineOptions {
            access: NetworkAccess::Offline,
            cache_dir: Some(cache.clone()),
            workspace: Some(cache),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let state = server.state();
    let id = state.sessions.create(None).unwrap();
    let mut coverage = state
        .sessions
        .with_mut(&id, |session| {
            service_report_network(session, &state.engine);
            service_report_run(session, &state.engine, 100., false)
        })
        .unwrap();
    service_report_partial(&mut coverage);
    let original = state.coverage.store(coverage).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let report = |handle: &str| {
        let params = json!({"session_id":id.as_str(),"analysis":"full_n_minus_one","service_direction":"downlink","minimum_margin_db":2.5,"coverage_id":handle});
        rt.block_on(server.analyze_network(Parameters(serde_json::from_value(params).unwrap())))
    };
    let finish = |job: Value| {
        let job = JobId::from_client_string(job["job_id"].as_str().unwrap());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match state.jobs.report(&job).unwrap().state {
                JobState::Succeeded { result } => break result,
                JobState::Running { .. } => {
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                other => panic!("{other:?}"),
            }
        }
    };
    let before = report(original.as_str()).unwrap().0;
    assert_service_report_parity(&before);
    let save = rt
        .block_on(
            server.save_coverage_artifact(Parameters(SaveCoverageArtifactParams {
                coverage_id: original.to_string(),
                path: path.clone(),
                overwrite: Some(true),
            })),
        )
        .unwrap()
        .0;
    assert_eq!(finish(save)["saved"], true);
    let load = |session_id, expected_coverage_id| {
        finish(
            rt.block_on(server.load_coverage_artifact(Parameters(
                crate::params::LoadCoverageArtifactParams {
                    path: path.clone(),
                    session_id,
                    expected_coverage_id,
                },
            )))
            .unwrap()
            .0,
        )
    };
    let unverified = load(Some(id.to_string()), None);
    assert_eq!(unverified["attachment"], "historical");
    assert!(
        unverified["reason"]
            .as_str()
            .unwrap()
            .contains("expected_coverage_id")
    );
    let current = load(Some(id.to_string()), Some(original.to_string()));
    assert_eq!(current["attachment"], "current", "{current}");
    assert_eq!(current["radius_m"], 100.);
    assert_eq!(current["contributors"], json!([3, 7]));
    assert_eq!(current["unavailable_paths"], 1);
    let handle = current["coverage_id"].as_str().unwrap();
    assert_ne!(handle, original.as_str());
    assert_eq!(before, report(handle).unwrap().0);
    let standalone = load(None, None);
    assert_eq!(standalone["attachment"], "historical");
    assert!(report(standalone["coverage_id"].as_str().unwrap()).is_err());
    let archived = load(Some(id.to_string()), Some(handle.to_owned()));
    assert_eq!(archived["attachment"], "historical");
    let other = state.sessions.create(None).unwrap();
    let same = state.sessions.with(&id, |s| s.mesh.clone()).unwrap();
    state.sessions.with_mut(&other, |s| s.mesh = same).unwrap();
    let foreign = load(Some(other.to_string()), Some(original.to_string()));
    assert_eq!(foreign["attachment"], "historical");
    assert!(foreign["reason"].as_str().unwrap().contains("this session"));
    state
        .sessions
        .with_mut(&id, |s| {
            let config = &mut s.mesh.config;
            config.coverage_hex_resolution_m = 100.;
            config.coverage_range_m = 1000.;
            config.coverage_workspace =
                Some(ridgecast_engine::coverage_workspace::CoverageWorkspace {
                    selected_nodes: vec![3, 7],
                    selection_order: vec![7, 3],
                    mode: ridgecast_engine::jobs::CoverageMode::TwoWayCoverage,
                    test_node: ridgecast_engine::coverage_workspace::default_test_node(),
                    land_cover: state.engine.land_cover_config(),
                    ..Default::default()
                });
        })
        .unwrap();
    let disabled = state.engine.land_cover_config();
    let mut defaults = disabled.clone();
    defaults.enabled = true;
    state.engine.set_land_cover_config(defaults);
    let via_workspace = load(Some(id.to_string()), None);
    assert_eq!(via_workspace["attachment"], "current", "{via_workspace}");
    let workspace_handle = via_workspace["coverage_id"].as_str().unwrap();
    state
        .sessions
        .with_mut(&id, |s| {
            let saved = s.mesh.config.coverage_workspace.as_mut().unwrap();
            saved.opacity = 0.42;
            saved.blur_radius += 1;
            saved.blend_mode = ridgecast_engine::display::OverlayBlendMode::Normal;
            s.mesh.config.smooth_coverage_colors = !s.mesh.config.smooth_coverage_colors;
        })
        .unwrap();
    assert_eq!(before, report(workspace_handle).unwrap().0);
    assert_eq!(load(Some(id.to_string()), None)["attachment"], "current");
    assert_eq!(
        load(Some(id.to_string()), Some(original.to_string()))["attachment"],
        "historical"
    );
    state.engine.set_land_cover_config(disabled);
    // Exercise the publication boundary directly. No timing sleeps or job races.
    let stage = || {
        let mut staged = ridgecast_engine::headless::coverage_archive::load(
            std::path::Path::new(&path),
            &Default::default(),
        )
        .unwrap();
        let guard = state
            .sessions
            .with(&id, |s| {
                let guard = super::coverage::ArchiveCommit::capture(s, &state.engine).unwrap();
                assert!(
                    staged
                        .attach_to_session(s, &state.engine, None, &Default::default())
                        .is_current()
                );
                guard
            })
            .unwrap();
        (state.coverage.prepare(staged), guard)
    };
    let (mut staged, guard) = stage();
    let count = state.coverage.retained_cells();
    state
        .sessions
        .with(&id, |_| {
            let err =
                super::coverage::publish_archive(state, &mut staged, Some(&guard)).unwrap_err();
            assert!(err.contains("busy"));
        })
        .unwrap();
    let (mut staged, guard) = stage();
    state
        .sessions
        .with_mut(&id, |s| s.solve_generation += 1)
        .unwrap();
    assert!(super::coverage::publish_archive(state, &mut staged, Some(&guard)).is_err());
    assert_eq!(state.coverage.retained_cells(), count);
    let (mut staged, guard) = stage();
    state
        .sessions
        .with_mut(&id, |s| {
            s.mesh
                .config
                .coverage_workspace
                .as_mut()
                .unwrap()
                .threshold_db += 1.
        })
        .unwrap();
    let count = state.coverage.retained_cells();
    assert!(super::coverage::publish_archive(state, &mut staged, Some(&guard)).is_err());
    assert_eq!(state.coverage.retained_cells(), count);
    assert_eq!(load(Some(id.to_string()), None)["attachment"], "historical");
    assert!(report(workspace_handle).is_err());
    state
        .sessions
        .with_mut(&id, |s| {
            let saved = s.mesh.config.coverage_workspace.as_mut().unwrap();
            saved.threshold_db -= 1.;
            saved.selected_nodes.pop();
        })
        .unwrap();
    assert_eq!(load(Some(id.to_string()), None)["attachment"], "historical");
    assert!(report(workspace_handle).is_err());
    state
        .sessions
        .with_mut(&id, |s| s.mesh.frequency_mhz += 1.)
        .unwrap();
    assert!(report(handle).is_err());
    let changed = load(Some(id.to_string()), Some(original.to_string()));
    assert_eq!(changed["attachment"], "historical");
    assert!(
        changed["reason"]
            .as_str()
            .unwrap()
            .contains("fresh calculation")
    );
    assert!(report(changed["coverage_id"].as_str().unwrap()).is_err());
    state
        .sessions
        .with_mut(&id, |s| {
            s.mesh.frequency_mhz -= 1.;
            s.mesh
                .config
                .coverage_workspace
                .as_mut()
                .unwrap()
                .selected_nodes
                .push(7);
        })
        .unwrap();
    // Keep an in-footprint WorldCover crop cold. Removal visits the disk
    // inventory without changing which tiles the manager has decoded.
    let land = state.engine.land_cover();
    let crop = land.cache_dir().join("worldcover_n43_w079.tif");
    ridgecast_engine::engine::landcover::write_test_crop(
        &mut std::fs::File::create(&crop).unwrap(),
        &vec![80; 3600 * 3600],
    );
    let stage_cold = || {
        let cold = state
            .sessions
            .with(&id, |s| service_report_run(s, &state.engine, 100., false))
            .unwrap();
        ridgecast_engine::headless::coverage_archive::save(
            std::path::Path::new(&path),
            &cold,
            true,
            &Default::default(),
        )
        .unwrap();
        stage()
    };
    let count = state.coverage.retained_cells();
    let (mut changed, changed_guard) = stage_cold();
    let decoded = land.data_revision();
    ridgecast_engine::engine::landcover::write_test_crop(
        &mut std::fs::File::create(&crop).unwrap(),
        &vec![10; 3600 * 3600],
    );
    ridgecast_engine::engine::disk_cache::note_file_written(&crop, crop.metadata().unwrap().len());
    assert_eq!(land.data_revision(), decoded);
    assert!(
        super::coverage::publish_archive(state, &mut changed, Some(&changed_guard)).is_err(),
        "cold crop write alone must reject publication"
    );
    assert_eq!(state.coverage.retained_cells(), count);
    // Recalculate against the replacement before independently testing removal.
    let (mut staged, guard) = stage_cold();
    let (mut closing, close_guard) = stage();
    let decoded = land.data_revision();
    std::fs::remove_file(&crop).unwrap();
    ridgecast_engine::engine::disk_cache::note_file_removed(&crop);
    assert_eq!(land.data_revision(), decoded);
    assert!(
        super::coverage::publish_archive(state, &mut staged, Some(&guard)).is_err(),
        "cold crop removal must reject publication"
    );
    assert_eq!(state.coverage.retained_cells(), count);
    state.sessions.close(&id).unwrap();
    assert!(
        super::coverage::publish_archive(state, &mut closing, Some(&close_guard))
            .unwrap_err()
            .contains("no open session")
    );
}

#[test]
fn analysis_service_report_parity() {
    use ridgecast_engine::analysis::fixtures::*;
    let cache =
        std::env::temp_dir().join(format!("ridgecast_service_parity_{}", std::process::id()));
    let server = RidgeCastServer::new(ServerOptions {
        engine: ridgecast_engine::headless::EngineOptions {
            access: ridgecast_engine::headless::NetworkAccess::Offline,
            cache_dir: Some(cache.clone()),
            workspace: Some(cache.clone()),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let state = server.state();
    let id = state.sessions.create(None).unwrap();
    let mut coverage = state
        .sessions
        .with_mut(&id, |session| {
            service_report_network(session, &state.engine);
            service_report_run(session, &state.engine, 100., false)
        })
        .unwrap();
    service_report_partial(&mut coverage);
    let cid = state.coverage.store(coverage).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let params = serde_json::json!({"session_id":id.as_str(),"analysis":"full_n_minus_one","service_direction":"downlink","minimum_margin_db":2.5,"coverage_id":cid.as_str()});
    let report = rt
        .block_on(server.analyze_network(Parameters(serde_json::from_value(params).unwrap())))
        .unwrap();
    assert_service_report_parity(&report.0);

    // Candidate ranking takes the asynchronous path with a frozen mesh.
    let only = state
        .sessions
        .with(&id, |session| {
            service_report_run(session, &state.engine, 100., true)
        })
        .unwrap();
    let only = state.coverage.store(only).unwrap();
    let params = serde_json::json!({"session_id":id.as_str(),"analysis":"rank_candidates","candidates":["7"],"coverage_id":only.as_str()});
    let job = rt
        .block_on(server.analyze_network(Parameters(serde_json::from_value(params).unwrap())))
        .unwrap();
    use ridgecast_engine::headless::{JobId, JobState};
    let job = JobId::from_client_string(job.0["job_id"].as_str().unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let result = loop {
        match state.jobs.report(&job).unwrap().state {
            JobState::Succeeded { result } => break result,
            JobState::Running { .. } => {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(
        result["service_study"]["omitted_contributors"],
        serde_json::json!([3])
    );
    let candidate = &result["candidates"][0];
    assert_eq!(candidate["ranking_available"], false);
    assert!(candidate["composite_score"].is_null());
    assert!(candidate["raw_metrics"]["added_coverage_cells"].is_null());
    assert_eq!(candidate["service"]["coverage_status"], "unavailable");

    use ridgecast_engine::headless::{JobContext, links};
    state
        .sessions
        .with_mut(&id, |session| {
            for node_id in [3, 7] {
                let mut radio = session.mesh.get_node(node_id).unwrap().clone();
                radio.shared_risk_groups = vec!["Tower".into()];
                if node_id == 7 {
                    radio.lon += 0.001;
                }
                session.mesh.update_node(node_id, radio);
            }
            use ridgecast_engine::vector_layers::{VectorFeature, VectorGeometry, VectorOverlay};
            let site = session.mesh.resolve_node(7).unwrap();
            session.mesh.config.vector_overlays.push(VectorOverlay {
                id: "hosts".into(),
                features: std::sync::Arc::new(vec![VectorFeature {
                    name: None,
                    geometry: VectorGeometry::Point {
                        lat: site.lat,
                        lon: site.lon,
                    },
                }]),
                ..Default::default()
            });
        })
        .unwrap();
    links::run_solve(
        &state.engine,
        &state.sessions,
        &id,
        &JobContext::standalone("links", "Offline tower fixture"),
    )
    .unwrap();
    let all = state
        .sessions
        .with(&id, |session| {
            service_report_run(session, &state.engine, 100., false)
        })
        .unwrap();
    let cid = state.coverage.store(all).unwrap();
    let params = serde_json::json!({"session_id":id.as_str(),"analysis":"compare_builds","candidates":["7"],"coverage_id":cid.as_str(),"kit_budget":0,"local_service":true,"build_objective":"population"});
    let job = rt
        .block_on(server.analyze_network(Parameters(serde_json::from_value(params).unwrap())))
        .unwrap();
    let job = JobId::from_client_string(job.0["job_id"].as_str().unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match state.jobs.report(&job).unwrap().state {
            JobState::Succeeded { result } => {
                let report = &result["report"];
                assert_eq!(report["service"], "local");
                assert_eq!(report["objective"], "population");
                assert_eq!(report["rows"].as_array().unwrap().len(), 1);
                assert_eq!(report["rows"][0]["sites"], serde_json::json!([]));
                break;
            }
            JobState::Running { .. } => {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            other => panic!("{other:?}"),
        }
    }
    let mut params = serde_json::json!({"session_id":id.as_str(),"analysis":"compare_builds","candidates":["7"],"coverage_id":cid.as_str(),"kit_budget":1,"placement":{"hosts":"missing"}});
    assert!(
        rt.block_on(
            server.analyze_network(Parameters(serde_json::from_value(params.clone()).unwrap()))
        )
        .is_err()
    );
    let mut run_placement = |placement| {
        params["placement"] = placement;
        let job = rt
            .block_on(
                server.analyze_network(Parameters(serde_json::from_value(params.clone()).unwrap())),
            )
            .unwrap();
        let job = JobId::from_client_string(job.0["job_id"].as_str().unwrap());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let result = loop {
            match state.jobs.report(&job).unwrap().state {
                JobState::Succeeded { result } => break result,
                JobState::Running { .. } => {
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                other => panic!("{other:?}"),
            }
        };
        result["report"].clone()
    };
    let report = run_placement(serde_json::json!({"require_permission":true}));
    assert_eq!(report["rows"].as_array().unwrap().len(), 1);
    assert_eq!(report["placement"]["settings"]["require_permission"], true);
    assert_eq!(report["placement"]["eligible_ids"], serde_json::json!([]));
    assert_eq!(
        report["placement"]["receipt"]["digest"]
            .as_array()
            .unwrap()
            .len(),
        32
    );
    assert!(
        report["exclusions"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("permission unverified")
    );
    let allowed = run_placement(serde_json::json!({"hosts":"hosts","require_permission":true}));
    assert_eq!(allowed["rows"].as_array().unwrap().len(), 2);
    assert_eq!(allowed["placement"]["eligible_sites_match_hosts"], true);
    assert_eq!(allowed["placement"]["eligible_ids"], serde_json::json!([7]));
    let params = serde_json::json!({"session_id":id.as_str(),"analysis":"group_outage","risk_groups":["Tower"],"coverage_id":cid.as_str()});
    let job = rt
        .block_on(server.analyze_network(Parameters(serde_json::from_value(params).unwrap())))
        .unwrap();
    let job = JobId::from_client_string(job.0["job_id"].as_str().unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let result = loop {
        match state.jobs.report(&job).unwrap().state {
            JobState::Succeeded { result } => break result,
            JobState::Running { .. } => {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(
        result["report"]["rows"][0]["removed"],
        serde_json::json!([3, 7])
    );
    assert_eq!(
        result["report"]["membership"]["groups"]["Tower"],
        serde_json::json!([3, 7])
    );
}

/// Calls a tool the way a client does: JSON arguments in, JSON or an error message out.
macro_rules! call {
    ($server:expr, $tool:ident, $args:tt) => {
        $server
            .$tool(Parameters(
                serde_json::from_value(serde_json::json!($args)).unwrap(),
            ))
            .await
            .map(|json| json.0)
            .map_err(|error| error.message.to_string())
    };
}

#[test]
fn imports_and_exports_round_trip_through_the_tools() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().to_owned();
    let file = |name: &str| dir.join(name).to_string_lossy().into_owned();
    std::fs::write(
        dir.join("sites.txt"),
        "Alpha,47.50,-122.25\nBravo,47.60,-122.35\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("route.geojson"),
        r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},
            "geometry":{"type":"LineString","coordinates":[[-122.3,47.5],[-122.2,47.6]]}}]}"#,
    )
    .unwrap();
    let server = RidgeCastServer::new(ServerOptions {
        allowed_dirs: vec![dir.clone()],
        engine: ridgecast_engine::headless::EngineOptions {
            access: ridgecast_engine::headless::NetworkAccess::Offline,
            cache_dir: Some(dir.join("cache")),
            workspace: Some(dir.clone()),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let session = server.state().sessions.create(Some(915.0)).unwrap();
    let id = serde_json::to_value(&session).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let sites = call!(server, import_site_list, {
            "session_id": id, "path": file("sites.txt"), "groups": ["Surveyed"]
        })
        .unwrap();
        assert_eq!(sites["added_nodes"], 2);

        let layer = call!(server, import_vector_layer, {
            "session_id": id, "path": file("route.geojson")
        })
        .unwrap();
        assert_eq!(layer["feature_count"], 1);
        assert_eq!(layer["embedded"], false);

        let gis = call!(server, export_gis, {
            "session_id": id, "output_dir": file("gis"), "base_filename": "net",
            "include_vector_layers": true
        })
        .unwrap();
        assert!(dir.join("gis/net_layers.geojson").is_file(), "{gis}");

        let link = call!(server, export_geojson_link, { "session_id": id }).unwrap();
        assert!(
            link["url"]
                .as_str()
                .unwrap()
                .starts_with("https://geojson.io/"),
            "{link}"
        );
        assert_eq!(link["nodes"], 2);
        let saved = call!(server, export_geojson_link, {
            "session_id": id, "path": file("link.txt")
        })
        .unwrap();
        assert!(saved.get("url").is_none());
        assert_eq!(
            std::fs::read_to_string(dir.join("link.txt")).unwrap(),
            link["url"].as_str().unwrap()
        );

        let none = call!(server, export_chirp_csv, {
            "session_id": id, "path": file("radios.csv")
        });
        assert!(none.unwrap_err().contains("No enabled repeaters"));
        assert!(!dir.join("radios.csv").exists());

        call!(server, export_project_bundle, {
            "session_id": id, "path": file("plan.rcbundle")
        })
        .unwrap();
        let clash = call!(server, export_project_bundle, {
            "session_id": id, "path": file("plan.rcbundle")
        });
        assert!(clash.unwrap_err().contains("already exists"));
        let opened = call!(server, open_project_bundle, {
            "path": file("plan.rcbundle"), "destination_dir": file("plan-project")
        })
        .unwrap();
        assert_eq!(opened["summary"]["node_count"], 2);
        assert_eq!(opened["adopted_assumptions"], false);
        let described = call!(server, describe_network, {
            "session_id": opened["session_id"]
        })
        .unwrap();
        assert_eq!(
            described["vector_layers"][0]["feature_count"], 1,
            "{described}"
        );

        let bad_tile = dir.join("tile.BIL");
        std::fs::write(&bad_tile, [0u8; 4]).unwrap();
        let error = call!(server, import_legacy_terrain, { "path": bad_tile });
        assert!(error.unwrap_err().contains("not an SRTM tile name"));

        // A scan saves a results file that the export tool can read back.
        let started = call!(server, start_site_finder, {
            "centre_lat": 47.55, "centre_lon": -122.3, "radius_m": 600.0,
            "resolution_m": 300.0, "range_m": 1000.0, "results_path": file("scan.json")
        })
        .unwrap();
        let mut status = serde_json::Value::Null;
        for _ in 0..600 {
            status = call!(server, job_status, { "job_id": started["job_id"] }).unwrap();
            if status["state"] != "running" && status["state"] != "queued" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(dir.join("scan.json").is_file(), "{status}");
        let exported = call!(server, export_site_candidates, {
            "source_path": file("scan.json"), "destination": file("sites.csv"), "format": "csv"
        })
        .unwrap();
        for _ in 0..600 {
            status = call!(server, job_status, { "job_id": exported["job_id"] }).unwrap();
            if status["state"] != "running" && status["state"] != "queued" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(dir.join("sites.csv").is_file(), "{status}");

        // Offline with an empty cache: every source is skipped, and no session appears.
        let before = server.state().sessions.list().unwrap().len();
        let offline = call!(server, import_node_sources, {});
        assert!(offline.unwrap_err().contains("skipped offline"));
        assert_eq!(server.state().sessions.list().unwrap().len(), before);
    });
}
