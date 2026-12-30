//! Disk migration through the real desktop history and offline engine.
//! A child process isolates desktop preferences and the download gate.
use crate::{
    app::RidgeCastApp,
    engine::{download_tracker, population::PopulationManager},
    export_job::ExportControl,
    headless::{
        CoverageRequest, Engine, JobContext, SessionStore, coverage, coverage_archive, links,
    },
    network_file::{read_network_file, write_network_file},
    network_recovery::{RecoveryRecord, read_records, write_record},
    project_bundle::{ProjectAssumptions, export_bundle, import_bundle},
};
use eframe::egui;
use ridgecast_engine::starter::Scenario;
use serde_json::json;
use std::{fs, path::Path, sync::Arc};

#[test]
fn release_qualification_project_round_trip() {
    const CHILD: &str = "RIDGECAST_RELEASE_TEST_ROOT";
    let Some(root) = std::env::var_os(CHILD).map(std::path::PathBuf::from) else {
        let dir = tempfile::tempdir().unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .current_dir(dir.path())
            .env(CHILD, dir.path())
            .args([
                "--exact",
                "app::test_frame::release::release_qualification_project_round_trip",
                "--nocapture",
            ])
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && log.contains("All migrations passed"),
            "{log}"
        );
        return;
    };
    assert!(root.starts_with(std::env::temp_dir()));
    assert_eq!(
        root.canonicalize().unwrap(),
        std::env::current_dir().unwrap().canonicalize().unwrap()
    );
    crate::shared_config::TEST_STORAGE
        .set(root.join("cache"))
        .unwrap();
    let tiles = root.join("tiles");
    let pack = Scenario::Mountain.materialize(&tiles, || Ok(())).unwrap();
    fs::copy(tiles.join("terrain_config.json"), "terrain_config.json").unwrap();
    let ctx = egui::Context::default();
    let mut app = RidgeCastApp::prepare_test_desktop(&ctx);
    let _offline = download_tracker::TestOfflineScope::new();
    let workspace = pack.mesh.config.coverage_workspace.unwrap();
    let engine = Engine::from_shared_managers(
        &tiles,
        pack.terrain,
        pack.land,
        Arc::new(PopulationManager::with_sources(
            Some(root.join("population")),
            vec![],
        )),
        Default::default(),
        workspace.land_cover.clone(),
    );
    assert!(engine.is_offline());
    for tag in [None, Some("0.4.0"), Some("0.5.0"), Some("1.0")] {
        let mut input = json!({
            "nodes":[
                {"id":1,"name":"A","lat":43.5,"lon":-78.5,"antenna_height_agl":28},
                {"id":2,"name":"B","lat":43.505,"lon":-78.51,"antenna_height_agl":18}
            ],
            "links":[], "frequency_mhz":915, "coverage_range_m":1600,
            "coverage_hex_resolution_m":80, "next_node_id":7, "note":"retain"
        });
        if let Some(tag) = tag {
            input["schema_version"] = json!(tag);
        } else {
            input["nodes"][0]["id"] = json!("first");
            input["nodes"][1]["id"] = json!("second");
        }
        for json in [false, true] {
            let folder = root.join(format!("{}-{json}", tag.unwrap_or("legacy")));
            fs::create_dir(&folder).unwrap();
            let path = folder.join(if json { "old.json" } else { "old.yaml" });
            let original = if json {
                input.to_string()
            } else {
                serde_yaml::to_string(&input).unwrap()
            };
            fs::write(&path, &original).unwrap();
            let (loaded, migrated) = read_network_file(&path).unwrap();
            assert_eq!(migrated, tag.is_none());
            app.mesh = loaded;
            app.set_nodes_hidden(&[1], true);
            assert!(app.mesh.get_node(1).unwrap().hidden);
            app.undo(&ctx);
            assert!(!app.mesh.get_node(1).unwrap().hidden);
            let copy = folder.join(if json { "copy.ridgecast" } else { "copy.json" });
            write_network_file(&copy, &app.mesh.to_state()).unwrap();
            let (mut saved, migrated) = read_network_file(&copy).unwrap();
            assert!(!migrated);
            assert_eq!(saved.get_node(1), app.mesh.get_node(1));
            assert_eq!(saved.get_node(2), app.mesh.get_node(2));
            assert_eq!(
                saved.to_state().next_node_id,
                if tag.is_none() { 3 } else { 7 }
            );
            assert_eq!(saved.config.file_extensions["note"], "retain");
            let baseline = saved.to_state();
            saved.config.coverage_workspace = Some(workspace.clone());
            let dir = folder.join("recovery");
            let record = RecoveryRecord {
                version: 1,
                document_id: "release".into(),
                original_path: Some(copy.clone()),
                disk_revision: None,
                captured_unix_ms: 1,
                state: Arc::new(saved.to_state()),
                saved_state: Some(Arc::new(baseline.clone())),
            };
            drop(write_record(&dir, &record).unwrap());
            let mut scan = read_records(&dir);
            assert!(scan.warnings.is_empty(), "{:?}", scan.warnings);
            let restored = scan.records.pop().unwrap().record;
            assert_eq!(
                restored.saved_state.unwrap().config.coverage_workspace,
                baseline.config.coverage_workspace
            );
            assert_ne!(
                baseline.config.coverage_workspace.as_ref(),
                Some(&workspace)
            );
            assert_eq!(
                restored.state.config.coverage_workspace.as_ref(),
                Some(&workspace)
            );
            let bundle = folder.join("portable.rcbundle");
            let assumptions = ProjectAssumptions {
                manifest_extensions: Default::default(),
                propagation: Default::default(),
                site_finder: Default::default(),
                terrain: Default::default(),
                land_cover: workspace.land_cover.clone(),
            };
            let control = ExportControl::default();
            export_bundle(&bundle, &restored.state, &assumptions, &control).unwrap();
            let bytes = fs::read(&bundle).unwrap();
            let imported = import_bundle(&bundle, &folder.join("unpacked"), &control).unwrap();
            let (network, _) = read_network_file(&imported.network_path).unwrap();
            assert_eq!(network.get_node(1), app.mesh.get_node(1));
            assert_eq!(network.get_node(2), app.mesh.get_node(2));
            assert_eq!(network.config.file_extensions["note"], "retain");
            assert!(network.links().next().is_none());
            solve_offline(&engine, &imported.network_path);
            assert_eq!(fs::read(bundle).unwrap(), bytes);
            assert_eq!(fs::read(path).unwrap(), original.as_bytes());
        }
    }
    eprintln!("All migrations passed");
}

fn solve_offline(engine: &Engine, path: &Path) {
    let sessions = SessionStore::new();
    let id = sessions.open(path).unwrap();
    let job = JobContext::standalone("qualification", "Migrated project");
    let result = links::run_solve(engine, &sessions, &id, &job).unwrap();
    assert_eq!(result.two_way_pairs, 1, "{result:?}");
    let (outcome, artifact) = sessions
        .with(&id, |session| {
            let request = CoverageRequest::from_project(session).unwrap();
            coverage::run_artifact(engine, session, &request, &job).unwrap()
        })
        .unwrap();
    assert!(outcome.covered_cells > 0);
    let control = ExportControl::default();
    let archive = path.with_extension("rccov");
    coverage_archive::save(&archive, &artifact, false, &control).unwrap();
    let original = fs::read(&archive).unwrap();
    let reopened = coverage_archive::load(&archive, &control).unwrap();
    let copy = archive.with_file_name("copy.rccov");
    coverage_archive::save(&copy, &reopened, false, &control).unwrap();
    let loaded = coverage_archive::load(&copy, &control).unwrap();
    assert_eq!(loaded.node_ids, vec![1]);
    assert_eq!(loaded.cells.len(), artifact.cells.len());
    assert_eq!(loaded.resolution_m, artifact.resolution_m);
    assert_eq!(fs::read(archive).unwrap(), original);
    let malformed = path.with_file_name("invalid.rccov");
    let mut future = original.clone();
    future[..8].copy_from_slice(b"RCCOV999");
    let mut corrupt = original.clone();
    corrupt[16] ^= 1;
    for bytes in [&corrupt[..], &original[..32], &future] {
        fs::write(&malformed, bytes).unwrap();
        let err = coverage_archive::load(&malformed, &control).unwrap_err();
        assert!(!err.trim().is_empty());
        assert_eq!(fs::read(&malformed).unwrap(), bytes);
    }
    assert!(download_tracker::begin_download().is_none());
}

#[test]
fn release_qualification_bad_files_stay_intact() {
    use std::io::Write;
    let root = tempfile::tempdir().unwrap();
    for (ext, text) in [
        ("json", "{"),
        ("yaml", "nodes: ["),
        ("json", "not JSON"),
        ("yaml", "nodes: corrupt"),
        ("json", r#"{"schema_version":"9.0","nodes":[],"links":[]}"#),
        ("yaml", "schema_version: '9.0'\nnodes: []\nlinks: []"),
    ] {
        let path = root.path().join(format!("original.{ext}"));
        fs::write(&path, text).unwrap();
        let err = read_network_file(&path).err().unwrap();
        assert!(err.contains("Could not parse network"), "{err}");
        if text.contains("9.0") {
            assert!(err.contains("Unsupported schema_version"), "{err}");
        }
        assert_eq!(fs::read(path).unwrap(), text.as_bytes());
    }
    let path = root.path().join("original.rcbundle");
    let destination = root.path().join("extract");
    let mut future = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    future
        .start_file("manifest.json", zip::write::SimpleFileOptions::default())
        .unwrap();
    let manifest = json!({
        "version": 2, "network": "network.json", "referenced_layers": [],
        "assumptions": ProjectAssumptions {
            manifest_extensions: Default::default(), propagation: Default::default(),
            site_finder: Default::default(), terrain: Default::default(), land_cover: Default::default(),
        }
    });
    future
        .write_all(&serde_json::to_vec(&manifest).unwrap())
        .unwrap();
    let archive = future.finish().unwrap().into_inner();
    for bytes in [
        b"corrupt".as_slice(),
        &archive[..archive.len() / 2],
        &archive,
    ] {
        fs::write(&path, bytes).unwrap();
        let err = import_bundle(&path, &destination, &ExportControl::default()).unwrap_err();
        assert!(!err.trim().is_empty());
        if bytes == archive {
            assert!(
                err.contains("Unsupported project bundle version 2"),
                "{err}"
            );
        }
        assert!(!destination.exists());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}
