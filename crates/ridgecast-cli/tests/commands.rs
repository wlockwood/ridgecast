//! Exercise the shipped argument parser, worker, output framing and file handling.
use ridgecast_engine::engine::terrain::TerrainManagerConfig;
use serde_json::Value;
use std::{path::Path, process::Command};

fn run(dir: &Path, args: &[&str], status: i32) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_ridgecast-cli"))
        .current_dir(dir)
        .args(["--workspace", ".", "--cache-dir", "cache", "--json"])
        .args(args)
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        output.status.code(),
        Some(status),
        "{args:?}: {stdout} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("panicked"));
    let value: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{stdout} ({e})"));
    if status != 0 {
        assert_eq!(value["exit_code"], status);
        assert!(value["error"].is_string());
    }
    value
}

fn sample(dir: &Path) {
    std::fs::write(
        dir.join("sample.yaml"),
        include_bytes!("../../../example-seattlenet.yaml"),
    )
    .unwrap();
}

#[test]
fn bad_flags_nonfinite_and_wrong_geometries_are_rejected_before_cache_creation() {
    let tmp = tempfile::tempdir().unwrap();
    for args in [
        &["coverage", "x", "--resolution", "NaN"][..],
        &["coverage", "x", "--project", "--node", "1"],
        &["coverage", "x", "--archive", "network.yaml"],
        &["site-finder", "--bounds", "0,0,1,1", "--frequency", "inf"],
        &["offline-prep", "--bounds", "170,10,-170,30"],
        &["offline-prep", "--bounds", "0,0,1"],
        &["analyze", "x", "--kind", "best_route", "--from", "A"],
        &["links", "--cache-dir", "--offline"],
        &["links", "x", "--overwrite"],
        &["links", "//server/share/input.json"],
        &["export", "in.yaml", "--out", "//files/out"],
        &["coverage", "in.yaml", "--cache-dir", "/dev/null"],
        &["export", "x", "--out", ".", "--format", "geotiff"],
    ] {
        run(tmp.path(), args, 2);
    }
    assert!(!tmp.path().join("cache").exists());
}

#[test]
fn saved_offline_policy_is_effective_without_command_line_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let config = TerrainManagerConfig {
        downloads_offline: true,
        ..Default::default()
    };
    std::fs::write(
        dir.join("terrain_config.json"),
        serde_json::to_vec(&config).unwrap(),
    )
    .unwrap();
    let report = run(
        dir,
        &[
            "offline-prep",
            "--bounds",
            "-122.355,47.676,-122.354,47.677",
            "--resolution",
            "200",
            "--range",
            "600",
            "--check",
        ],
        0,
    );
    assert_eq!(report["offline"], true);
    assert_eq!(report["check_only"], true);
    assert_eq!(report["checked_source_data"], true);
}

#[test]
fn offline_solve_route_and_vector_export_preserve_user_files() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    sample(dir);
    let result = run(
        dir,
        &["links", "sample.yaml", "--offline", "--csv", "solved.csv"],
        0,
    );
    assert_eq!(result["nodes_considered"], 5);
    assert_eq!(result["offline"], true);
    assert!(result["terrain_notice"].is_string());
    assert!(
        std::fs::read_to_string(dir.join("solved.csv"))
            .unwrap()
            .starts_with("source_id,target_id,")
    );
    let route = run(
        dir,
        &[
            "analyze",
            "sample.yaml",
            "--kind",
            "best_route",
            "--from",
            "Phinney Hub",
            "--to",
            "Crown Hill Relay",
            "--offline",
        ],
        0,
    );
    assert_eq!(route["analysis"], "best_route");
    let args = [
        "export",
        "sample.yaml",
        "--offline",
        "--out",
        "maps",
        "--format",
        "geojson",
    ];
    let export = run(dir, &args, 0);
    assert_eq!(export["nodes_exported"], 6);
    let destination = dir.join("maps/ridgecast_network.geojson");
    std::fs::write(&destination, b"existing").unwrap();
    run(dir, &args, 1);
    assert_eq!(std::fs::read(&destination).unwrap(), b"existing");
    let mut replace = args.to_vec();
    replace.push("--overwrite");
    run(dir, &replace, 0);
    assert!(
        std::fs::read_to_string(&destination)
            .unwrap()
            .contains("FeatureCollection")
    );
    assert_eq!(
        std::fs::read(dir.join("sample.yaml")).unwrap(),
        include_bytes!("../../../example-seattlenet.yaml")
    );
}

#[test]
fn archived_cells_export_as_geotiff_and_malformed_archives_fail() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    sample(dir);
    let report = run(
        dir,
        &[
            "coverage",
            "sample.yaml",
            "--offline",
            "--node",
            "Phinney Hub",
            "--resolution",
            "200",
            "--range",
            "600",
            "--archive",
            "run.rccov",
        ],
        0,
    );
    assert_eq!(report["nodes_computed"], 1);
    let args = [
        "export",
        "sample.yaml",
        "--offline",
        "--out",
        "maps",
        "--format",
        "geotiff",
        "--archive",
        "run.rccov",
    ];
    let export = run(dir, &args, 0);
    assert!(export["coverage_cells_exported"].as_u64().unwrap() > 0);
    let tiff = dir.join("maps/ridgecast_coverage.tif");
    let before = std::fs::read(&tiff).unwrap();
    assert!(before.starts_with(b"II") || before.starts_with(b"MM"));
    std::fs::write(dir.join("run.rccov"), b"damaged").unwrap();
    run(dir, &args, 1);
    assert_eq!(std::fs::read(&tiff).unwrap(), before);
}

#[test]
fn area_commands_accept_west_south_east_north_and_distinguish_missing_data() {
    let tmp = tempfile::tempdir().unwrap();
    let mut args = [
        "offline-prep",
        "--offline",
        "--bounds",
        "-122.355,47.676,-122.354,47.677",
        "--resolution",
        "200",
        "--range",
        "600",
    ];
    let report = run(tmp.path(), &args, 0);
    assert_eq!(report["check_only"], true);
    assert_eq!(report["ready"], false);
    args[0] = "site-finder";
    let sites = run(tmp.path(), &args, 0);
    assert!(sites["candidates"].is_array());
    assert_eq!(sites["resolution_m"], 200.);
}

#[test]
fn overwrite_never_replaces_the_input_network() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("same.csv");
    let network = include_bytes!("../../../example-seattlenet.yaml");
    std::fs::write(&input, network).unwrap();
    let result = run(
        tmp.path(),
        &[
            "links",
            "same.csv",
            "--csv",
            "./same.csv",
            "--overwrite",
            "--offline",
        ],
        1,
    );
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("different files")
    );
    assert_eq!(std::fs::read(input).unwrap(), network);
}
