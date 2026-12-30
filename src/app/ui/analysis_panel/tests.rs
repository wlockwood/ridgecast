use super::parameters::{lora_kbit_per_second, phy_rate_presets};
use super::readiness::{apply_route_swap, fingerprint_of, incomplete_link_graph_reason};
use super::results::sweep_table_ui;
use crate::analysis::connectivity::BackboneConnectivityResult;
use crate::analysis::routing::{RouteRequest, find_best_route};
use crate::app::RidgeCastApp;
use eframe::egui;

use super::*;

fn checked_child_dir(variable: &str) -> std::path::PathBuf {
    let root = std::env::current_dir().unwrap().canonicalize().unwrap();
    let temp = std::env::temp_dir().canonicalize().unwrap();
    let expected = std::path::PathBuf::from(std::env::var_os(variable).unwrap())
        .canonicalize()
        .unwrap();
    assert!(root.starts_with(temp));
    assert_eq!(root, expected);
    root
}

#[test]
fn service_report_parity() {
    use crate::analysis::fixtures::three_cell_failure;
    let report = three_cell_failure([Some(0.), Some(12.), None]);
    let known_total = report.service.known_population;
    let known_cells = report.service.population_known_cells.unwrap();
    let total_cells = report.service.affected_cells.unwrap();
    assert_eq!((known_total, known_cells, total_cells), (Some(12.0), 2, 3));
    assert_eq!(report.service.population_missing_cells, Some(1));
    assert_eq!(three_cell_failure([None; 3]).service.known_population, None);
    assert_eq!(
        three_cell_failure([Some(0.); 3]).service.known_population,
        Some(0.)
    );
    for (weights, known, exact, status) in [
        ([Some(0.), Some(12.), None], "12", "", "partial"),
        ([None; 3], "", "", "unavailable"),
        ([Some(0.); 3], "0", "0", "complete"),
    ] {
        let impact = three_cell_failure(weights);
        let csv = RidgeCastApp::analysis_csv_for(
            &AnalysisOutcome::Service(Box::new(impact)),
            &["Hub, West".into()],
            &[41],
            None,
        );
        let row = csv_row(&csv);
        assert_eq!(row["failed_node"], "Hub, West");
        assert_eq!(row.get("failed_node_id").map(String::as_str), Some("41"));
        assert_eq!(row["known_population"], known);
        assert_eq!(row["population_lost"], exact);
        assert_eq!(row["population_status"], status);
        assert_eq!(row["facilities_lost"], "");
    }
}

#[test]
fn link_graph_readiness_uses_completed_input_identity_even_without_edges() {
    assert_eq!(
        incomplete_link_graph_reason(false, false, Some("inputs")),
        None
    );
    assert!(
        incomplete_link_graph_reason(true, false, Some("inputs"))
            .unwrap()
            .contains("finish")
    );
    assert!(
        incomplete_link_graph_reason(false, true, None)
            .unwrap()
            .contains("interrupted")
    );
    assert!(
        incomplete_link_graph_reason(false, false, None)
            .unwrap()
            .contains("Calculate")
    );
}

#[test]
fn ordered_route_endpoints_follow_the_directed_graph() {
    use crate::graph::models::{DirectedLink, NodeProfile};
    use crate::graph::routing::MeshNetwork;
    let mut mesh = MeshNetwork::new();
    for id in [3, 7] {
        mesh.add_node(NodeProfile {
            id,
            enabled: true,
            ..Default::default()
        });
    }
    mesh.add_link(DirectedLink {
        source_id: 7,
        target_id: 3,
        path_loss_db: 120.0,
        snr_db: 10.0,
        rsl_dbm: -92.0,
        receiver_noise: None,
        provenance: Default::default(),
    });
    let (snapshot, _) = crate::analysis::builder::build_snapshot(&mesh, &Default::default());
    let selected = [3, 7].into_iter().collect();
    let selection_pair = |selection_order| {
        crate::app::independent_paths::selected_pair(selection_order, &selected).unwrap()
    };
    let route = |(source, destination)| {
        let ix = |id| {
            snapshot
                .nodes
                .iter()
                .find(|node| node.project_id == id)
                .unwrap()
                .ix
        };
        find_best_route(
            &snapshot,
            &RouteRequest {
                source: ix(source),
                destination: ix(destination),
                policy: margin_policy(0.0),
                objective: RouteObjective::FewestHops,
                minimum_margin_db_tenths: None,
                avoid_nodes: Vec::new(),
                avoid_risk_groups: Vec::new(),
            },
        )
    };
    let first_selected = selection_pair(&[7, 3]);
    assert!(route(apply_route_swap(first_selected, 1, None)).is_some());
    let fallback = selection_pair(&[]);
    assert!(route(apply_route_swap(fallback, 1, None)).is_none());
    assert!(route(apply_route_swap(fallback, 1, Some((1, fallback)))).is_some());
}

#[test]
fn analysis_result_pager_renders_bounded_pages_and_clamps_reused_state() {
    use crate::app::test_frame::RunTestFrame;
    let ctx = egui::Context::default();
    let id = egui::Id::new("analysis-pager-fixture");
    for (total, page, expected_count, first, last) in [
        (251, 0, 100, 0, 99),
        (251, 2, 51, 200, 250),
        (5, usize::MAX, 5, 0, 4),
    ] {
        ctx.data_mut(|data| data.insert_temp(id, page));
        let output = ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1600.0, 10_000.0),
                )),
                ..Default::default()
            },
            |ui| {
                for row in analysis_result_page(ui, id, total) {
                    ui.label(format!("Row {row}"));
                }
            },
        );
        let labels: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text().starts_with("Row ") => {
                    Some(text.galley.text().to_owned())
                }
                _ => None,
            })
            .collect();
        assert_eq!(labels.len(), expected_count);
        assert_eq!(labels.first().unwrap(), &format!("Row {first}"));
        assert_eq!(labels.last().unwrap(), &format!("Row {last}"));
    }
    assert_eq!(ctx.data(|data| data.get_temp::<usize>(id)), Some(0));
}

#[test]
fn analysis_result_connectivity_totals_and_csv_cover_rows_beyond_current_page() {
    let display = ConnectivityDisplay::prepare(BackboneConnectivityResult {
        all_connected: false,
        backbone_components: 1,
        statuses: (0..251)
            .map(
                |index| crate::analysis::connectivity::NodeConnectivityStatus {
                    node: index,
                    downlink_reachable: index != 250,
                    uplink_reachable: index != 0 && index != 250,
                    two_way_reachable: index != 0 && index != 250,
                    hop_count_to_backbone: Some(1),
                    preferred_backbone: Some(1),
                },
            )
            .collect(),
    });
    assert_eq!(display.disconnected_count(ServiceDirection::Downlink), 1);
    assert_eq!(display.disconnected_count(ServiceDirection::Uplink), 2);
    assert_eq!(display.disconnected_count(ServiceDirection::TwoWay), 2);
    let csv = RidgeCastApp::analysis_csv_for(
        &AnalysisOutcome::Connectivity(Box::new(display)),
        &[],
        &[],
        None,
    );
    let rows: Vec<_> = csv.lines().skip(1).collect();
    assert_eq!(rows.len(), 251);
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row.split(',').next().unwrap(), index.to_string());
    }
}

fn sweep_fixture(rows: usize) -> NMinusOneResult {
    NMinusOneResult {
        rows: (0..rows)
            .map(|index| crate::analysis::sweep::NMinusOneRow {
                service: Default::default(),
                failed_node: index as NodeIx,
                newly_disconnected: index,
                largest_component_after: 1,
                components_after: 1,
                severity: if index == 0 { 1.0 } else { 5.0 },
                population_lost: (index == 1).then_some(123.0),
                coverage_cells_lost: None,
            })
            .collect(),
        scope_size: rows,
        canceled: false,
        warnings: Vec::new(),
    }
}

#[test]
fn sweep_display_prepares_severity_ties_and_metadata_without_reordering_model() {
    let display = SweepDisplay::prepare(sweep_fixture(3));
    assert_eq!(display.order, [1, 2, 0]);
    assert_eq!(display.worst, Some(1));
    assert!(display.has_demand);
    assert_eq!(
        display
            .rows
            .iter()
            .map(|row| row.failed_node)
            .collect::<Vec<_>>(),
        [0, 1, 2]
    );
    assert_eq!(
        display
            .rows
            .iter()
            .map(|row| row.severity)
            .collect::<Vec<_>>(),
        [1.0, 5.0, 5.0]
    );
}

#[test]
fn sweep_display_pages_bound_rows_and_clamp_an_old_page() {
    let display = SweepDisplay::prepare(sweep_fixture(251));
    assert_eq!(display.page_range(0), 0..100);
    assert_eq!(display.page_range(1), 100..200);
    assert_eq!(display.page_range(2), 200..251);
    assert_eq!(display.page_range(usize::MAX), 200..251);
    assert_eq!(SweepDisplay::prepare(sweep_fixture(0)).page_range(0), 0..0);
}

#[test]
fn sweep_display_renders_only_one_page_and_csv_keeps_every_raw_row() {
    use crate::app::test_frame::RunTestFrame;
    let display = SweepDisplay::prepare(sweep_fixture(251));
    let names: Vec<_> = (0..251).map(|index| format!("Site {index}")).collect();
    for (page, expected) in [(0, 100), (1, 100), (2, 51)] {
        let ctx = egui::Context::default();
        let output = ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1600.0, 10_000.0),
                )),
                ..Default::default()
            },
            |ui| sweep_table_ui(ui, &display, &names, page),
        );
        let rendered_names = output.shapes.iter().filter(|shape| {
                matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text().starts_with("Site "))
            }).count();
        assert_eq!(
            rendered_names, expected,
            "the egui table must render only its current page"
        );
    }
    let csv = RidgeCastApp::analysis_csv_for(
        &AnalysisOutcome::Sweep(Box::new(display)),
        &names,
        &(0..251).collect::<Vec<_>>(),
        None,
    );
    let rows: Vec<_> = csv.lines().skip(1).collect();
    assert_eq!(rows.len(), 251);
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row.split(',').next().unwrap(), format!("Site {index}"));
    }
}

/// Result guards notice actual authored/RF mutations, while mere reads and
/// an unchanged editor do not force a worker restart.
#[test]
fn the_fingerprint_tracks_live_graph_edits_and_frequency() {
    use crate::graph::models::NodeProfile;
    use crate::graph::routing::MeshNetwork;

    let node = |id: u32, lat: f64| NodeProfile {
        id,
        lat,
        lon: -122.0,
        ..NodeProfile::default()
    };

    let mut mesh = MeshNetwork::new();
    for (id, lat) in [(1, 47.1), (2, 47.2), (3, 47.3)] {
        mesh.add_node(node(id, lat));
    }
    let original = fingerprint_of(&mesh);
    mesh.update_node(1, mesh.get_node(1).unwrap().clone());
    let _ = mesh.systems_mut();
    assert_eq!(fingerprint_of(&mesh), original);
    for change in 0..3 {
        let before = fingerprint_of(&mesh);
        let mut edited = mesh.get_node(2).unwrap().clone();
        match change {
            0 => edited.lat = 47.9,
            1 => edited.is_backbone = true,
            _ => edited.shared_risk_groups.push("shared-tower".into()),
        }
        mesh.update_node(2, edited);
        assert_ne!(fingerprint_of(&mesh), before);
    }
    let before_frequency = fingerprint_of(&mesh);
    mesh.frequency_mhz += 1.0;
    assert_ne!(fingerprint_of(&mesh), before_frequency);
    let before_link = fingerprint_of(&mesh);
    mesh.add_link(crate::graph::models::DirectedLink {
        source_id: 1,
        target_id: 2,
        path_loss_db: 120.0,
        snr_db: 10.0,
        rsl_dbm: -92.0,
        receiver_noise: None,
        provenance: Default::default(),
    });
    assert_ne!(fingerprint_of(&mesh), before_link);
    let before_clear = fingerprint_of(&mesh);
    mesh.clear_links();
    assert_ne!(fingerprint_of(&mesh), before_clear);
}

/// Pins the LoRa rate formula against values a radio's own settings screen
/// would report, so a wrong preset shows up here rather than as a plausible
/// but wrong throughput estimate.
#[test]
fn lora_rates_match_the_published_mode_figures() {
    // MeshCore's US default: SF7, 50 kHz, CR 4/5.
    assert!((lora_kbit_per_second(7, 50.0, 5) - 2.1875).abs() < 0.001);
    // Meshtastic LongFast: SF11, 250 kHz, CR 4/5.
    assert!((lora_kbit_per_second(11, 250.0, 5) - 1.074).abs() < 0.001);
    // Meshtastic ShortFast: SF7, 250 kHz, CR 4/5.
    assert!((lora_kbit_per_second(7, 250.0, 5) - 10.9375).abs() < 0.001);
    // Halving the bandwidth halves the rate; a weaker coding rate raises it.
    assert!(
        (lora_kbit_per_second(11, 125.0, 5) - lora_kbit_per_second(11, 250.0, 5) / 2.0).abs()
            < 1e-9
    );
    assert!(lora_kbit_per_second(11, 250.0, 8) < lora_kbit_per_second(11, 250.0, 5));
}

#[test]
fn the_default_rate_is_the_meshcore_default_and_presets_agree() {
    let presets = phy_rate_presets();
    let meshcore = presets
        .iter()
        .find(|preset| preset.label == "MeshCore default")
        .expect("the MeshCore preset must exist");
    assert_eq!(default_phy_rate_kbps(), meshcore.kbit_per_second);

    // The two mesh stacks use different modulation, so a preset list that
    // reported one rate for both would mean one of them had been mis-entered.
    let longfast = presets
        .iter()
        .find(|preset| preset.label == "Meshtastic LongFast")
        .expect("the LongFast preset must exist");
    assert!(meshcore.kbit_per_second > longfast.kbit_per_second);

    // The two packet presets are baud rates on binary modulation, where one
    // symbol carries one bit, so kbaud and kbit/s coincide.
    let aprs: Vec<f64> = presets
        .iter()
        .filter(|preset| preset.label.starts_with("APRS"))
        .map(|preset| preset.kbit_per_second)
        .collect();
    assert_eq!(aprs, vec![1.2, 9.6]);

    // "Unknown" must stay zero: that is what makes throughput report
    // Not available rather than inventing a figure.
    assert!(
        presets
            .iter()
            .any(|preset| preset.label == "Unknown" && preset.kbit_per_second == 0.0)
    );
}

#[test]
fn an_unknown_rate_leaves_the_snapshot_without_one() {
    let mut state = AnalysisUiState::default();
    assert!(state.snapshot_options(0).nominal_phy_rate_bps.is_some());

    state.phy_rate_kbps = 0.0;
    assert_eq!(state.snapshot_options(0).nominal_phy_rate_bps, None);
    assert!(state.describe_policy().contains("no PHY rate"));

    // A rate in kbit/s reaches the analysis layer in bit/s.
    state.phy_rate_kbps = 9.6;
    assert_eq!(
        state.snapshot_options(0).nominal_phy_rate_bps,
        Some(9_600.0)
    );
}

impl RidgeCastApp {
    fn service_input(&self) -> Option<super::jobs::AnalysisSource<'_>> {
        self.service_input_at(
            self.ready_service_data()
                .expect("expected a verified revision"),
        )
    }
}

// Keep the real terminal message queued while the next UI frame observes a
// crop change, independent of how quickly the worker runs on this machine.
fn queue_completed_analysis(app: &mut RidgeCastApp) {
    let rx = app.analysis.rx.take().unwrap();
    let (tx, queued) = std::sync::mpsc::channel();
    loop {
        match rx.recv_timeout(std::time::Duration::from_secs(30)).unwrap() {
            AnalysisMessage::Progress { .. } => {}
            AnalysisMessage::Failed(reason) => panic!("{reason}"),
            done @ AnalysisMessage::Done { .. } => {
                tx.send(done).unwrap();
                app.analysis.rx = Some(queued);
                return;
            }
        }
    }
}

#[test]
fn service_readiness_targets() {
    use crate::graph::models::{NodeProfile, NodeType};
    use crate::graph::routing::MeshNetwork;
    // Isolate desktop process globals, downloads and storage from the rest of the suite.
    const CHILD: &str = "RIDGECAST_SERVICE_READINESS_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .current_dir(dir.path())
            .env(CHILD, dir.path())
            .args([
                "--exact",
                "app::ui::analysis_panel::tests::service_readiness_targets",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(
            child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    }
    let root = checked_child_dir(CHILD);
    crate::shared_config::TEST_STORAGE
        .set(root.join("cache"))
        .unwrap();
    std::fs::write(
        "terrain_config.json",
        serde_json::to_vec(&crate::engine::terrain::TerrainManagerConfig {
            downloads_offline: true,
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    let ctx = egui::Context::default();
    let mut app = RidgeCastApp::prepare_test_desktop(&ctx);
    app.stop_calculations();
    app.link_run.links_superseded = false;
    let node = |id| NodeProfile {
        id,
        enabled: true,
        is_backbone: id == 3,
        lat: 0.,
        lon: 0.,
        ..Default::default()
    };
    for kind in [
        AnalysisKindUi::PopulationService,
        AnalysisKindUi::FacilityService,
        AnalysisKindUi::NodeFailure,
    ] {
        app.mesh = MeshNetwork::new();
        for id in [3, 7, 11] {
            app.mesh.add_node(node(id));
        }
        app.mesh.links_inputs = Some("current".into());
        app.selection.selected_nodes = [7].into_iter().collect();
        let check = |app: &RidgeCastApp| app.analysis_blocker(kind).map_or(Ok(()), Err);
        let true_origin = check(&app);
        app.mesh.remove_node(7);
        app.mesh.links_inputs = Some("current".into());
        let missing_target = check(&app);
        assert!(missing_target.is_err() && true_origin.is_ok());
        app.start_analysis(&ctx, kind);
        assert!(
            app.analysis.running.is_none() && app.analysis.error.as_deref().unwrap().contains("7")
        );
        for invalid in [
            NodeProfile {
                enabled: false,
                ..node(7)
            },
            NodeProfile {
                node_type: NodeType::Marker,
                ..node(7)
            },
        ] {
            app.mesh.add_node(invalid);
            app.mesh.links_inputs = Some("current".into());
            assert!(check(&app).is_err());
            app.mesh.remove_node(7);
        }
    }
    // A flat synthetic tile makes the repeat solve yield a measured cell
    // count. Prime it before the race so the data revision stays constant.
    let dem = root.join("3dep13/USGS_13_n44w079.tif");
    std::fs::create_dir_all(dem.parent().unwrap()).unwrap();
    tiff::encoder::TiffEncoder::new(std::fs::File::create(dem).unwrap())
        .unwrap()
        .new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
        .unwrap()
        .write_data(&[120.; 4])
        .unwrap();
    app.terrain_manager = std::sync::Arc::new(
        crate::engine::terrain::TerrainManager::with_config_prepared(
            Some(root.clone()),
            crate::engine::terrain::TerrainManagerConfig {
                downloads_offline: true,
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        ),
    );
    assert_eq!(
        app.terrain_manager.get_elevation_blocking(43.25, -78.75),
        120.
    );
    app.land_cover_config.enabled = false;
    app.radio_settings
        .propagation_settings
        .itm_dsm
        .land_cover_blobs = false;
    app.coverage_settings.algorithm = crate::jobs::CoverageAlgorithm::VertexGrid;
    for id in [3, 7, 11] {
        app.mesh.add_node(NodeProfile {
            hidden: id == 7,
            lat: 43.25,
            lon: -78.75,
            coverage_resolution_m: 100.,
            ..node(id)
        });
    }
    app.mesh.links_inputs = Some("current".into());
    app.selection.selected_nodes = [7].into_iter().collect();
    app.coverage_settings.range_m = 500.;
    app.coverage_settings.hex_resolution_m = 100.;
    let land = app.land_cover_manager.clone();
    let cold = land.cache_dir().join("worldcover_n36_e139.tif");
    let wait_for_refresh = || {
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while land.ready_data_revision().is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    };
    let loaded = land.cache_dir().join("worldcover_n35_e139.tif");
    std::fs::create_dir_all(land.cache_dir()).unwrap();
    crate::engine::landcover::write_test_crop(
        &mut std::fs::File::create(&loaded).unwrap(),
        &vec![10; 3600 * 3600],
    );
    assert!(land.load_cached_tile_for_point_arc(35.5, 139.5).is_some());
    ctx.set_pixels_per_point(2.);
    use crate::app::test_frame::RunTestFrame;
    ctx.all_styles_mut(|s| {
        s.animation_time = 0.;
        s.interaction.tooltip_delay = 0.;
        s.interaction.tooltip_grace_time = 0.;
    });
    let frame = |app: &mut RidgeCastApp, events: Vec<egui::Event>| {
        let mut response = None;
        let output = ctx.run_test_frame(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                response = Some(app.service_repair_ui(ui));
            },
        );
        (response.unwrap(), output)
    };
    let kind = AnalysisKindUi::PopulationService;
    crate::engine::disk_cache::note_file_removed(&cold);
    assert_eq!(
        app.analysis_blocker(kind).as_deref(),
        Some(super::readiness::CHECKING_CROPS)
    );
    wait_for_refresh();
    let (response, _) = frame(&mut app, vec![]);
    assert!(response.enabled());
    let pos = response.rect.center();
    assert_eq!(ctx.pixels_per_point(), 2.);
    let hover = egui::Event::PointerMoved(pos);
    frame(&mut app, vec![hover]);
    frame(&mut app, vec![]);
    let (_, help) = frame(&mut app, vec![]);
    assert!(help.shapes.iter().any(
        |s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("Keeps the map"))
    ));
    let map = app.coverage_display.cache.clone();
    let settings = (
        app.coverage_settings.mode,
        app.coverage_settings.merge_mode,
        app.coverage_settings.all_sites,
    );
    for pressed in [true, false] {
        frame(
            &mut app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }],
        );
    }
    assert!(app.repairing_service());
    assert!(!frame(&mut app, vec![]).0.enabled());
    app.start_service_repair(&ctx);
    let wait = |app: &mut RidgeCastApp| {
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        while app.repairing_service() {
            assert!(
                Instant::now() < deadline,
                "Timed out waiting for service repair"
            );
            app.poll_analysis(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    // Hold the worker reply until the first repair is accepted. This
    // reproduces the race independently of which worker runs faster.
    app.start_analysis(&ctx, kind);
    assert_eq!(app.analysis.running, Some(kind));
    assert!(app.analysis.pending_coverage_version.is_none());
    let lagging = app.analysis.rx.take().unwrap();
    wait(&mut app);
    assert_eq!(
        app.analysis.pending_fingerprint,
        app.analysis_fingerprint(app.ready_service_data().unwrap())
    );
    assert!(
        app.analysis.running.is_none(),
        "first accepted coverage must supersede an overlapping service analysis without evidence"
    );
    drop(lagging);
    assert!(app.analysis.outcome.is_none());
    let accepted = app
        .service_input()
        .unwrap_or_else(|| panic!("{}", app.analysis.repair.status));
    assert!(accepted.repaired);
    assert_eq!(
        accepted.source.version, 1,
        "duplicate submission must not supersede a running solve"
    );
    assert_eq!(
        accepted
            .source
            .nodes
            .iter()
            .map(|n| n.id)
            .collect::<Vec<_>>(),
        [3, 7, 11]
    );
    let cells = accepted.cells.clone();
    assert!(!cells.is_empty());
    // A valid rerun exercises the worker's input and inventory digests.
    // The selected non-hub has no links, so its loss changes zero cells.
    let analyze = |app: &mut RidgeCastApp, kind| {
        app.start_analysis(&ctx, kind);
        assert_eq!(app.analysis.running, Some(kind));
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        while app.analysis.running.is_some() {
            assert!(Instant::now() < deadline);
            app.poll_analysis(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(app.analysis.error.is_none(), "{:?}", app.analysis.error);
        assert_eq!(app.analysis.outcome_kind, Some(kind));
    };
    analyze(&mut app, kind);
    let Some(AnalysisOutcome::Service(result)) = app.analysis.outcome.as_ref() else {
        panic!("expected a service result")
    };
    assert_eq!(result.failed_node, 1);
    assert_eq!(
        result.coverage_cells_lost,
        Some(0),
        "{:?}",
        app.analysis.warnings
    );
    assert_eq!(result.population_lost, None);
    let stale = |app: &mut RidgeCastApp| {
        let mut visible = false;
        for _ in 0..3 {
            let output =
                ctx.run_test_frame(egui::RawInput::default(), |ui| app.show_analysis_window(ui));
            visible = output.shapes.iter().any(
                |s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("stale")),
            );
        }
        visible
    };
    assert!(!stale(&mut app));
    let report = app.analysis.outcome_json.clone();
    // Exercise the actual Re-run control with an idle, accepted report.
    // Trigger a new cache event on every pass, including egui layout retries.
    let rerun_frame = |app: &mut RidgeCastApp, pending: bool, events| {
        let output = ctx.run_test_frame(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                if pending {
                    crate::engine::disk_cache::note_file_removed(&cold);
                }
                app.show_analysis_window(ui);
            },
        );
        let button = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == "Re-run" => Some((
                    text.visual_bounding_rect().center(),
                    text.fallback_color.a(),
                )),
                _ => None,
            })
            .expect("Re-run should remain visible");
        wait_for_refresh();
        button
    };
    let (_, enabled) = rerun_frame(&mut app, false, vec![]);
    let (pos, disabled) = rerun_frame(&mut app, true, vec![]);
    assert!(
        disabled < enabled,
        "Re-run should be disabled during refresh"
    );
    rerun_frame(&mut app, true, vec![egui::Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        rerun_frame(
            &mut app,
            true,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }],
        );
    }
    assert!(app.analysis.running.is_none() && app.analysis.error.is_none());
    // A cache event can also land after the click and before dispatch.
    crate::engine::disk_cache::note_file_removed(&cold);
    app.start_analysis(&ctx, kind);
    wait_for_refresh();
    assert_eq!(rerun_frame(&mut app, false, vec![]).1, enabled);
    assert!(app.analysis.running.is_none() && app.analysis.error.is_none());
    assert!(std::sync::Arc::ptr_eq(&report, &app.analysis.outcome_json));
    app.start_analysis(&ctx, kind);
    queue_completed_analysis(&mut app);
    crate::engine::disk_cache::note_file_removed(&cold);
    app.poll_analysis(&ctx);
    assert_eq!(
        app.analysis.running,
        Some(kind),
        "wait for the cold crop check"
    );
    assert!(std::sync::Arc::ptr_eq(&report, &app.analysis.outcome_json));
    wait_for_refresh();
    app.poll_analysis(&ctx);
    assert!(app.analysis.running.is_none() && app.analysis.error.is_none());
    assert!(!std::sync::Arc::ptr_eq(&report, &app.analysis.outcome_json));
    assert!(std::sync::Arc::ptr_eq(
        &cells,
        app.service_input().unwrap().cells
    ));
    let (button, _) = frame(&mut app, vec![]);
    button.request_focus();
    frame(
        &mut app,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert!(app.repairing_service());
    app.cancel_service_repair();
    app.poll_analysis(&ctx);
    assert!(std::sync::Arc::ptr_eq(
        &cells,
        app.service_input().unwrap().cells
    ));
    assert!(
        !stale(&mut app),
        "a canceled repair cannot change the accepted source"
    );
    app.start_service_repair(&ctx);
    app.queue_completed_repair();
    crate::engine::disk_cache::note_file_removed(&cold);
    app.poll_analysis(&ctx);
    assert!(
        app.repairing_service(),
        "do not consume the queued repair yet"
    );
    wait_for_refresh();
    assert!(std::sync::Arc::ptr_eq(
        &cells,
        app.service_input().unwrap().cells
    ));
    wait(&mut app);
    assert_eq!(app.service_input().unwrap().source.version, 3);
    assert!(
        stale(&mut app),
        "a replacement solve must mark prior service results stale"
    );
    analyze(&mut app, AnalysisKindUi::BackboneConnectivity);
    app.start_service_repair(&ctx);
    wait(&mut app);
    assert_eq!(app.service_input().unwrap().source.version, 4);
    assert!(
        !stale(&mut app),
        "graph-only results are independent of coverage"
    );
    let report = app.analysis.outcome_json.clone();
    app.start_service_repair(&ctx);
    app.queue_completed_repair();
    app.start_analysis(&ctx, kind);
    queue_completed_analysis(&mut app);
    std::fs::remove_file(&loaded).unwrap();
    crate::engine::disk_cache::note_file_removed(&loaded);
    app.poll_analysis(&ctx);
    assert!(app.repairing_service() && app.analysis.running.is_some());
    wait_for_refresh();
    app.poll_analysis(&ctx);
    assert!(!app.repairing_service() && app.service_input().is_none());
    assert!(app.analysis.running.is_none() && app.analysis.error.is_some());
    assert!(std::sync::Arc::ptr_eq(&report, &app.analysis.outcome_json));
    assert!(stale(&mut app));
    app.start_service_repair(&ctx);
    app.mesh.remove_node(7);
    app.poll_analysis(&ctx);
    assert!(!app.repairing_service() && app.service_input().is_none());
    assert_eq!(app.selection.selected_nodes, [7].into_iter().collect());
    assert!(std::sync::Arc::ptr_eq(&map, &app.coverage_display.cache));
    assert_eq!(
        settings,
        (
            app.coverage_settings.mode,
            app.coverage_settings.merge_mode,
            app.coverage_settings.all_sites
        )
    );
}

#[test]
fn service_readiness_snapshot_checks_membership_hubs_and_repair_ids() {
    use crate::analysis::builder::build_snapshot;
    use crate::analysis::evidence::{CoverageNeed, CoverageSource};
    use crate::analysis::readiness::{
        AnalysisField, AnalysisNeed, Repair, prepare_service, validate_request,
    };
    use crate::graph::models::{NodeProfile, NodeType};
    let mut mesh = crate::graph::routing::MeshNetwork::new();
    for id in [3, 7, 9, 11] {
        let mut radio = NodeProfile {
            id,
            enabled: id != 9,
            is_backbone: id == 3,
            ..Default::default()
        };
        if id == 11 {
            radio.node_type = NodeType::Marker;
        }
        mesh.add_node(radio);
    }
    let (all, _) = build_snapshot(
        &mesh,
        &SnapshotOptions {
            include_disabled: true,
            include_markers: true,
            ..Default::default()
        },
    );
    for id in [9, 11, 42] {
        let ids = [id];
        let need = AnalysisKindUi::PopulationService.need(&ids, (None, None), false);
        let errors = validate_request(&all, &need, None).unwrap_err();
        assert_eq!(errors[0].field, AnalysisField::FailedNode);
        assert_eq!(errors[0].nodes, [id]);
        assert_eq!(errors[0].repair, Repair::SelectRadio);
    }
    let (snapshot, _) = build_snapshot(&mesh, &Default::default());
    for ids in [&[7, 7][..], &[3], &[9], &[11], &[42], &[]] {
        let need = AnalysisKindUi::RankCandidates.need(ids, (None, None), false);
        assert!(validate_request(&snapshot, &need, None).is_err());
    }
    let need = AnalysisKindUi::FacilityService.need(&[7], (None, None), false);
    let inputs = validate_request(&snapshot, &need, None).unwrap();
    assert_eq!(inputs.failed, Some(1));
    assert!(
        inputs
            .omissions
            .iter()
            .any(|i| i.repair == Repair::EditFacilities)
    );
    let coverage = CoverageNeed {
        version: 4,
        input_digest: [1; 32],
        contributors: snapshot.node_project_ids.clone(),
    };
    let subset = CoverageSource {
        version: 4,
        contributors: std::sync::Arc::from([7]),
        mode: crate::jobs::CoverageMode::TwoWayCoverage,
        merge: crate::jobs::CoverageMergeMode::MaxFadeMargin,
        radius_m: 100.,
        outcome: Default::default(),
    };
    let partial = prepare_service(
        &snapshot,
        need,
        Some((subset, &coverage, &[])),
        &margin_policy(0.),
        None,
        &CancellationToken::new(),
    )
    .unwrap();
    let mut warnings = Vec::new();
    assert!(partial.complete_grid(&mut warnings).is_none());
    assert!(warnings.contains(&AnalysisWarning::MissingContributors { nodes: vec![3] }));
    mesh.remove_node(3);
    let (no_hub, _) = build_snapshot(&mesh, &Default::default());
    let graph = AnalysisNeed {
        backbone: true,
        ..Default::default()
    };
    assert_eq!(
        validate_request(&no_hub, &graph, None).unwrap_err()[0].repair,
        Repair::MarkHub
    );
}

#[test]
fn service_report_parity_csv_identities_survive_reordering_and_duplicate_names() {
    use crate::analysis::{facilities::FacilityStatus, fixtures::three_cell_failure};
    let names = ["Relay, East".into(), "Relay, East".into()];
    for (ids, failed, survivor) in [([41, 73], 0, 1), ([73, 41], 1, 0)] {
        let mut impact = three_cell_failure([Some(0.); 3]);
        impact.failed_node = failed;
        impact.facility_service = Some(vec![FacilityStatus {
            id: "clinic".into(),
            name: "Clinic".into(),
            baseline_served: Some(true),
            surviving_served: Some(true),
            baseline_serving_sites: vec![0, 1],
            surviving_serving_sites: vec![survivor],
            unavailable_reason: None,
        }]);
        let csv = RidgeCastApp::analysis_csv_for(
            &AnalysisOutcome::Service(Box::new(impact)),
            &names,
            &ids,
            None,
        );
        let row = csv_row(&csv);
        assert_eq!(row["failed_node"], "Relay, East");
        assert_eq!(row["failed_node_id"], "41");
        assert_eq!(row["baseline_sites"], "41;73");
        assert_eq!(row["surviving_sites"], "73");

        let sweep = SweepDisplay::prepare(sweep_fixture(2));
        let csv = RidgeCastApp::analysis_csv_for(
            &AnalysisOutcome::Sweep(Box::new(sweep)),
            &names,
            &ids,
            None,
        );
        let rows = csv::Reader::from_reader(csv.as_bytes())
            .deserialize::<std::collections::HashMap<String, String>>()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(rows.len(), 2);
        for (row, id) in rows.iter().zip(ids) {
            assert_eq!(row["failed_node"], "Relay, East");
            assert_eq!(row["failed_node_id"], id.to_string());
        }
    }
}

fn csv_row(csv: &str) -> std::collections::HashMap<String, String> {
    csv::Reader::from_reader(csv.as_bytes())
        .deserialize()
        .next()
        .unwrap()
        .unwrap()
}

#[test]
fn service_report_parity_desktop_and_headless() {
    use crate::analysis::fixtures::*;
    use ridgecast_engine::headless as head;
    use std::sync::Arc;
    use std::time::Duration;
    const CHILD: &str = "RIDGECAST_SERVICE_REPORT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .current_dir(dir.path())
            .env(CHILD, dir.path())
            .args([
                "--exact",
                "app::ui::analysis_panel::tests::service_report_parity_desktop_and_headless",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(
            child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    }
    let root = checked_child_dir(CHILD);
    crate::shared_config::TEST_STORAGE
        .set(root.join("cache"))
        .unwrap();
    std::fs::write(
        "terrain_config.json",
        serde_json::to_vec(&crate::engine::terrain::TerrainManagerConfig {
            downloads_offline: true,
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    let ctx = egui::Context::default();
    let mut app = RidgeCastApp::prepare_test_desktop(&ctx);
    app.stop_calculations();
    app.link_run.links_superseded = false;
    let engine = head::Engine::new(head::EngineOptions {
        workspace: Some(root.clone()),
        cache_dir: Some(root.join("source")),
        access: head::NetworkAccess::Offline,
        ..Default::default()
    })
    .unwrap();
    let mut session = head::Session {
        id: head::SessionId::from_client_string("study"),
        origin: None,
        dirty: false,
        migrated_on_load: false,
        solve_generation: 0,
        mesh: crate::graph::routing::MeshNetwork::new(),
    };
    service_report_network(&mut session, &engine);
    let layer=crate::vector_layers::VectorOverlay{
        id:"district".into(),name:"District".into(),enabled:false,
        features:Arc::new(crate::vector_layers::parse_geojson(r#"{"type":"Polygon","coordinates":[[[-78.754,43.248],[-78.746,43.248],[-78.746,43.252],[-78.754,43.252],[-78.754,43.248]]]}"#).unwrap()),
        ..Default::default()
    };
    session.mesh.config.vector_overlays.push(layer.clone());
    let line = super::routes::test_layer();
    session.mesh.config.vector_overlays.push(line.clone());
    let mut artifact = service_report_run(&session, &engine, 100., false);
    let run_line = |session: &head::Session, artifact: &head::CoverageArtifact| {
        head::routes::analyze_route(
            &engine,
            session,
            artifact,
            head::routes::RouteRequest {
                layer_id: "course",
                index: 0,
                threshold_db: 2.5,
            },
            &CancellationToken::new(),
        )
    };
    let expected_line = run_line(&session, &artifact).unwrap();
    session.mesh.config.vector_overlays[1].enabled = true;
    session.mesh.config.vector_overlays[1].stroke_width += 1.;
    assert!(
        artifact.validate_binding(&session, &engine).is_err(),
        "Historical archive checks stay strict"
    );
    let styled = run_line(&session, &artifact).unwrap();
    assert_eq!(styled.report.served_m, expected_line.report.served_m);
    let old = session.mesh.frequency_mhz;
    session.mesh.frequency_mhz += 1.;
    assert!(run_line(&session, &artifact).is_err());
    session.mesh.frequency_mhz = old;
    let receipt = artifact.provenance.as_mut().unwrap().outcome.take();
    assert!(run_line(&session, &artifact).is_err());
    artifact.provenance.as_mut().unwrap().outcome = receipt;
    session.mesh.config.vector_overlays[1] = line.clone();
    let expected_area = head::gaps::summarize_polygon(
        &engine,
        &session,
        &artifact,
        "district",
        2.5,
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(expected_area.totals.served_km2 > 0.);
    assert!(
        head::gaps::summarize_polygon(
            &engine,
            &session,
            &artifact,
            "missing",
            2.5,
            &CancellationToken::new()
        )
        .is_err()
    );
    let report = |artifact| {
        let mut request = head::AnalysisRequest::new(head::AnalysisKind::FullNMinusOne);
        request.overrides.direction = Some(ServiceDirection::Downlink);
        request.overrides.minimum_margin_db = Some(2.5);
        request.coverage = Some(Arc::new(artifact));
        request.population = Some(engine.population().clone());
        serde_json::to_value(
            head::analyze::run_with_engine(&session, &request, &CancellationToken::new(), &engine)
                .unwrap(),
        )
        .unwrap()
    };
    let hub = |report: &serde_json::Value| {
        report["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["node_id"] == 3)
            .unwrap()["service"]
            .clone()
    };
    let full = report(service_report_run(&session, &engine, 100., false));
    service_report_partial(&mut artifact);
    let partial_cells = artifact.cells.clone();
    let partial_outcome = artifact.provenance.as_ref().unwrap().outcome.unwrap();
    let partial = report(artifact);
    assert_service_report_parity(&partial);

    app.mesh = crate::graph::routing::MeshNetwork::from_state(session.mesh.to_state());
    app.mesh.links_inputs = Some("synthetic".into());
    app.terrain_manager = engine.terrain().clone();
    app.land_cover_manager = engine.land_cover().clone();
    app.population_manager = engine.population().clone();
    app.land_cover_config = engine.land_cover_config();
    app.radio_settings.propagation_settings = engine.propagation();
    app.coverage_settings.mode = crate::jobs::CoverageMode::TwoWayCoverage;
    app.coverage_settings.merge_mode = crate::jobs::CoverageMergeMode::MaxFadeMargin;
    app.coverage_settings.algorithm = crate::jobs::CoverageAlgorithm::VertexGrid;
    app.coverage_settings.range_m = 1000.;
    app.coverage_settings.angular_resolution_deg = 1.;
    app.sync_analysis_profile();
    app.analysis.direction = ServiceDirection::Downlink;
    app.analysis.minimum_margin_db = 2.5;
    let wait = |app: &mut RidgeCastApp| {
        let deadline = Instant::now() + Duration::from_secs(45);
        while app.coverage_run.is_calculating_coverage
            || app.analysis.running.is_some()
            || app.repairing_service()
        {
            assert!(Instant::now() < deadline);
            app.process_background_messages(&ctx);
            app.poll_analysis(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let solve = |app: &mut RidgeCastApp, radius, ids: &[u32]| {
        app.coverage_settings.hex_resolution_m = radius;
        app.selection.selected_nodes = ids.iter().copied().collect();
        app.selection.selected_node_recency = ids.iter().rev().copied().collect();
        app.trigger_coverage_for_selection(&ctx, false);
        wait(app);
        assert!(app.current_service_coverage().is_some());
    };
    let analyze = |app: &mut RidgeCastApp| {
        app.start_analysis(&ctx, AnalysisKindUi::NMinusOneSweep);
        wait(app);
        assert!(app.analysis.error.is_none(), "{:?}", app.analysis.error);
        serde_json::from_str::<serde_json::Value>(&app.analysis.outcome_json).unwrap()
    };
    solve(&mut app, 50., &[3, 7]);
    let fine = hub(&analyze(&mut app));
    solve(&mut app, 100., &[3, 7]);
    crate::app::coverage_archive::exercise_exchange(&mut app, &ctx, &root);
    let coarse = hub(&analyze(&mut app));
    assert_eq!(fine["radius_m"], 50.);
    assert_eq!(coarse["radius_m"], 100.);
    for field in ["area_km2", "known_population"] {
        let ratio = fine[field].as_f64().unwrap() / coarse[field].as_f64().unwrap();
        assert!((ratio - 1.).abs() < 0.1, "{fine} vs {coarse}");
    }
    assert_eq!(coarse, hub(&full));
    app.vectors.overlays = vec![line];
    super::routes::exercise_controls(&mut app, &ctx);
    let old = app.vectors.overlays.clone();
    app.vectors.overlays[0].enabled = true;
    app.finish_vector_edit(old);
    wait(&mut app);
    super::routes::check_result(&mut app, &ctx, &expected_line);
    super::route_plan::exercise_planned_drive(&mut app, &ctx);
    wait(&mut app);
    assert!(app.analysis.error.is_none(), "{:?}", app.analysis.error);
    let planned: serde_json::Value = serde_json::from_str(&app.analysis.outcome_json).unwrap();
    let planned = &planned["route_coverage"];
    assert_eq!(planned["layer_id"], "osrm-driving");
    assert!(planned["report"]["total_m"].as_f64().unwrap() > expected_line.report.total_m);
    super::route_plan::edit_planned_drive(&mut app);
    super::route_plan::exercise_offline_drive(&mut app, &ctx, &root);
    wait(&mut app);
    assert!(app.analysis.error.is_none(), "{:?}", app.analysis.error);
    let offline: serde_json::Value = serde_json::from_str(&app.analysis.outcome_json).unwrap();
    assert_eq!(offline["route_coverage"]["layer_id"], "offline-osm-driving");
    assert!(
        offline["route_coverage"]["report"]["total_m"]
            .as_f64()
            .unwrap()
            > 500.0
    );
    super::route_plan::edit_planned_drive(&mut app);
    app.vectors.overlays = vec![layer];
    super::areas::exercise_controls(&mut app, &ctx);
    let old = app.vectors.overlays.clone();
    app.vectors.overlays[0].enabled = true;
    app.finish_vector_edit(old);
    wait(&mut app);
    assert!(app.analysis.error.is_none(), "{:?}", app.analysis.error);
    let output: serde_json::Value = serde_json::from_str(&app.analysis.outcome_json).unwrap();
    let area = &output["area"];
    assert_eq!(area["polygons_sha256"], expected_area.polygons_sha256);
    let mut csv = csv::Reader::from_reader(app.analysis.outcome_csv.as_bytes());
    let row: std::collections::HashMap<String, String> = csv.deserialize().next().unwrap().unwrap();
    assert_eq!(row["mode"], expected_area.mode);
    assert_eq!(row["contributor_ids"], "3;7");
    assert_eq!(row["radius_m"], "100");
    let mut quoted = expected_area;
    quoted.layer_id = "test,\"area\"\n2".into();
    let escaped = super::areas::csv(&quoted);
    let mut parsed = csv::Reader::from_reader(escaped.as_bytes());
    let record: std::collections::HashMap<String, String> =
        parsed.deserialize().next().unwrap().unwrap();
    assert_eq!(record["layer_id"], quoted.layer_id);
    let expected_area = quoted;
    assert_eq!(
        area["service_study"]["direction"],
        serde_json::to_value(ServiceDirection::TwoWay).unwrap()
    );
    let expected = serde_json::to_value(expected_area.totals).unwrap();
    for metric in [
        "union_km2",
        "served_km2",
        "unserved_km2",
        "missing_km2",
        "outside_domain_km2",
        "known_population",
    ] {
        assert!(
            (area["totals"][metric].as_f64().unwrap() - expected[metric].as_f64().unwrap()).abs()
                < 1e-6,
            "{metric}"
        );
    }
    let accepted = app.analysis.outcome_json.clone();
    let stale = |app: &RidgeCastApp| {
        app.study_changed(
            AnalysisKindUi::ServiceArea,
            app.analysis.outcome_fingerprint,
            app.analysis.outcome_area.as_deref(),
            app.analysis.outcome_coverage_version,
            app.ready_service_data().unwrap(),
        )
    };
    let old = app.vectors.overlays.clone();
    app.vectors.overlays[0].fill_color = [255, 0, 0, 100];
    app.finish_vector_edit(old);
    assert_ne!(
        app.analysis.outcome_fingerprint,
        app.analysis_fingerprint(app.ready_service_data().unwrap())
    );
    assert!(
        !stale(&app),
        "Changing layer appearance must preserve accepted service totals."
    );
    app.analysis.minimum_margin_db += 1.;
    assert!(stale(&app));
    app.analysis.minimum_margin_db -= 1.;
    app.mesh.config.facilities = Some(Default::default());
    assert!(stale(&app));
    app.mesh.config.facilities = None;
    assert!(!stale(&app));
    app.start_analysis(&ctx, AnalysisKindUi::ServiceArea);
    Arc::make_mut(&mut app.vectors.overlays[0].features).clear();
    assert!(stale(&app));
    app.poll_analysis(&ctx);
    assert!(app.analysis.running.is_none());
    assert!(Arc::ptr_eq(&accepted, &app.analysis.outcome_json));
    app.coverage_settings.merge_mode = crate::jobs::CoverageMergeMode::BestUnit;
    assert_eq!(hub(&analyze(&mut app)), coarse);
    app.coverage_settings.merge_mode = crate::jobs::CoverageMergeMode::MaxFadeMargin;

    // Report the same qualified grid through the desktop CSV builder.
    let (snapshot, _) = crate::analysis::builder::build_snapshot(&app.mesh, &Default::default());
    let mut source = app
        .current_service_coverage()
        .unwrap()
        .run_metadata()
        .service_source();
    source.outcome = partial_outcome;
    source.version = partial_outcome.service.unwrap().version;
    let policy = margin_policy(2.5);
    let cancel = CancellationToken::new();
    let evidence = crate::analysis::evidence::CoverageEvidence::build(
        source,
        &partial_cells,
        &snapshot,
        &policy,
        Some(engine.population()),
        &cancel,
    )
    .unwrap();
    let prepared = crate::analysis::readiness::PreparedService {
        inputs: Default::default(),
        evidence: Some(evidence),
    };
    let study = prepared.study(ServiceDirection::Downlink, &policy);
    assert_eq!(
        serde_json::to_value(&study).unwrap(),
        partial["service_study"]
    );
    let grid = prepared.report_grid(&mut vec![]).unwrap();
    let result = crate::analysis::sweep::n_minus_one_sweep(
        &snapshot,
        &policy,
        &crate::analysis::sweep::FailureOptions {
            direction: ServiceDirection::Downlink,
            ..Default::default()
        },
        &Default::default(),
        Some(&grid.index),
        grid.population.as_ref(),
        &cancel,
        &|_| {},
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&result.rows[0].service).unwrap(),
        hub(&partial)
    );
    let display = SweepDisplay::prepare(result);
    use crate::app::test_frame::RunTestFrame;
    ctx.set_pixels_per_point(2.);
    let output = ctx.run_test_frame(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(2200., 720.),
            )),
            ..Default::default()
        },
        |ui| sweep_table_ui(ui, &display, &[], 0),
    );
    assert!(output.shapes.iter().any(|s| {
        matches!(&s.shape, egui::Shape::Text(t)
            if t.galley.text().contains("1 unknown") && t.galley.text().contains('≥'))
    }));
    let csv = RidgeCastApp::analysis_csv_for(
        &AnalysisOutcome::Sweep(Box::new(display)),
        &[],
        &snapshot.node_project_ids,
        Some(&study),
    );
    let row = csv_row(&csv);
    assert_eq!(row["failed_node_id"], "3");
    assert_eq!(row["direction"], "downlink");
    assert_eq!(row["contributors"], "3;7");
    assert_eq!(row["unknown_cells"], "1");
    assert_eq!(row["coverage_cells_lost"], "");
    assert_eq!(
        row["known_population"].parse::<f64>().unwrap(),
        hub(&partial)["known_population"].as_f64().unwrap()
    );

    solve(&mut app, 100., &[7]);
    let subset = analyze(&mut app);
    assert_eq!(
        subset["service_study"]["omitted_contributors"],
        serde_json::json!([3])
    );
    assert_eq!(hub(&subset)["coverage_status"], "unavailable");
    app.start_service_repair(&ctx);
    assert!(app.repairing_service());
    wait(&mut app);
    assert!(app.service_input().unwrap().repaired);
    assert_eq!(hub(&analyze(&mut app)), hub(&full));

    // Exercise both adapters on an actual offline link solve, including the
    // sampled receiver floors used to stamp the network.
    let sessions = head::SessionStore::new();
    let id = sessions.create(None).unwrap();
    sessions
        .with_mut(&id, |s| {
            s.mesh = crate::graph::routing::MeshNetwork::from_state(session.mesh.to_state());
            s.mesh.config.snr_color_marginal = -5.25;
            for (id, groups) in [
                (3, vec!["feed".into(), "Tower".into()]),
                (7, vec!["Tower".into()]),
            ] {
                let mut profile = s.mesh.get_node(id).unwrap().clone();
                profile.shared_risk_groups = groups;
                if id == 7 {
                    profile.lon += 0.001;
                }
                s.mesh.update_node(id, profile);
            }
        })
        .unwrap();
    head::links::run_solve(
        &engine,
        &sessions,
        &id,
        &head::JobContext::standalone("links", "Offline outage fixture"),
    )
    .unwrap();
    let session = sessions.handle(&id).unwrap();
    let session = session.lock().unwrap();
    let mut request = head::AnalysisRequest::new(head::AnalysisKind::GroupOutage);
    request.risk_groups = vec!["feed".into(), "Tower".into()];
    request.joint_outage = true;
    request.overrides.direction = Some(ServiceDirection::Downlink);
    request.overrides.minimum_margin_db = Some(2.54);
    request.coverage = Some(Arc::new(service_report_run(&session, &engine, 100., false)));
    request.population = Some(engine.population().clone());
    let report =
        head::analyze::run_with_engine(&session, &request, &CancellationToken::new(), &engine)
            .unwrap();
    let value = serde_json::to_value(report).unwrap();
    assert_eq!(
        value["report"]["rows"][0]["removed"],
        serde_json::json!([3, 7])
    );
    app.mesh = crate::graph::routing::MeshNetwork::from_state(session.mesh.to_state());
    assert_eq!(app.mesh.config.snr_color_marginal, -5.25);
    app.sync_analysis_profile();
    app.analysis.direction = ServiceDirection::Downlink;
    app.analysis.minimum_margin_db = 2.54;
    solve(&mut app, 100., &[3, 7]);
    outage_shared_dependency_controls(&ctx, &mut app);
    wait(&mut app);
    assert!(app.analysis.error.is_none(), "{:?}", app.analysis.error);
    let desktop: serde_json::Value = serde_json::from_str(&app.analysis.outcome_json).unwrap();
    assert_eq!(desktop["outage"]["rows"], value["report"]["rows"]);
    let row = csv_row(&app.analysis.outcome_csv);
    assert_eq!(row["removed_ids"], "3;7");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&row["group_members"]).unwrap(),
        serde_json::json!({"Tower":[3,7],"feed":[3]})
    );
    let output = ctx.run_test_frame(egui::RawInput::default(), |ui| app.analysis_result_ui(ui));
    assert!(output.shapes.iter().any(
        |s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("Lost coverage"))
    ));
    request.kind = head::AnalysisKind::CompareBuilds;
    request.risk_groups.clear();
    request.joint_outage = false;
    request.candidate_ids = vec![7];
    request.builds.budget = 1;
    let expected =
        head::analyze::run_with_engine(&session, &request, &CancellationToken::new(), &engine)
            .unwrap();
    let expected = serde_json::to_value(expected).unwrap();
    let original_profile = app.mesh.config.analysis_profile.clone();
    let revision = app.network_document.revision;
    super::comparison::exercise(&mut app, &ctx);
    wait(&mut app);
    assert!(app.analysis.error.is_none(), "{:?}", app.analysis.error);
    let desktop: serde_json::Value = serde_json::from_str(&app.analysis.outcome_json).unwrap();
    assert_eq!(desktop["builds"]["rows"], expected["report"]["rows"]);
    assert_eq!(
        desktop["builds"]["proposals"],
        expected["report"]["proposals"]
    );
    assert_eq!(desktop["builds"]["rows"].as_array().unwrap().len(), 2);
    assert_eq!(app.mesh.config.analysis_profile, original_profile);
    assert_eq!(app.network_document.revision, revision);
    let row = csv_row(&app.analysis.outcome_csv);
    assert_eq!(row["proposals"], "7");
    assert_eq!(row["budget"], "1");
    let output = ctx.run_test_frame(egui::RawInput::default(), |ui| app.analysis_result_ui(ui));
    assert!(
        output.shapes.iter().any(
            |s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("Baseline"))
        )
    );
    app.analysis.builds.selected = Some(0);
    assert!(app.build_preview().is_some());
    app.close_analysis_window();
    app.analysis.show_window = true;
    assert!(app.build_preview().is_none());
    app.site_settings.placement.require_permission = true;
    app.analysis.builds.use_placement = true;
    app.start_analysis(&ctx, AnalysisKindUi::CompareBuilds);
    wait(&mut app);
    assert!(app.analysis.error.is_none(), "{:?}", app.analysis.error);
    let screened: serde_json::Value = serde_json::from_str(&app.analysis.outcome_json).unwrap();
    assert_eq!(screened["builds"]["rows"].as_array().unwrap().len(), 1);
    assert_eq!(
        screened["builds"]["placement"]["settings"]["require_permission"],
        true
    );
    assert_eq!(
        screened["builds"]["placement"]["decisions"][0]["status"],
        "needs_review"
    );
    let output = ctx.run_test_frame(egui::RawInput::default(), |ui| app.analysis_result_ui(ui));
    assert!(output.shapes.iter().any(|s|matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("permission unverified"))));
    app.analysis.builds.selected = Some(0);
    assert!(app.build_preview().is_some());
    let last = app.analysis.outcome_json.clone();
    app.start_analysis(&ctx, AnalysisKindUi::CompareBuilds);
    app.site_settings.placement.require_permission = false;
    wait(&mut app);
    assert!(
        app.analysis
            .error
            .as_ref()
            .is_some_and(|e| e.contains("changed"))
    );
    assert!(Arc::ptr_eq(&last, &app.analysis.outcome_json));
    assert!(app.build_preview().is_none());
    app.analysis.builds.use_placement = false;
    let accepted = app.analysis.outcome_json.clone();
    app.start_analysis(&ctx, AnalysisKindUi::CompareBuilds);
    app.analysis.builds.settings.budget = 2;
    wait(&mut app);
    assert!(
        app.analysis
            .error
            .as_ref()
            .is_some_and(|e| e.contains("changed"))
    );
    assert!(Arc::ptr_eq(&accepted, &app.analysis.outcome_json));
    app.mesh.links_inputs = Some("obsolete".into());
    app.start_analysis(&ctx, AnalysisKindUi::GroupOutage);
    wait(&mut app);
    assert!(
        app.analysis
            .error
            .as_ref()
            .is_some_and(|e| e.contains("Solve links")),
        "{:?}",
        app.analysis.error
    );
    assert!(Arc::ptr_eq(&accepted, &app.analysis.outcome_json));
    super::sensitivity::exercise(&mut app, &ctx);
}

fn outage_shared_dependency_controls(ctx: &egui::Context, app: &mut RidgeCastApp) {
    use crate::app::test_frame::RunTestFrame;
    ctx.set_pixels_per_point(2.);
    ctx.all_styles_mut(|s| {
        s.animation_time = 0.;
        s.interaction.tooltip_delay = 0.;
        s.interaction.tooltip_grace_time = 0.;
    });
    let frame = |app: &mut RidgeCastApp, events| {
        let mut button = None;
        let output = ctx.run_test_frame(
            egui::RawInput {
                // Advance past egui's post-click tooltip suppression before
                // moving to a different control.
                time: Some(ctx.input(|i| i.time) + 0.2),
                events,
                ..Default::default()
            },
            |ui| {
                button = Some(app.outage_controls_ui(ui));
            },
        );
        (button.unwrap(), output)
    };
    let position = |output: &egui::FullOutput, label: &str| {
        output.shapes.iter().find_map(|s| {
            if let egui::Shape::Text(t) = &s.shape
                && t.galley.text().starts_with(label)
            {
                Some(t.visual_bounding_rect().center())
            } else {
                None
            }
        })
    };
    assert!(!frame(app, vec![]).0.enabled());
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while position(&frame(app, vec![]).1, "Tower (").is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(ctx.pixels_per_point(), 2.);
    for label in ["Tower (", "feed (", "One joint incident"] {
        let pos = position(&frame(app, vec![]).1, label).unwrap();
        frame(app, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            frame(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        }
    }
    let (button, _) = frame(app, vec![]);
    assert!(button.enabled());
    frame(app, vec![egui::Event::PointerMoved(button.rect.center())]);
    frame(app, vec![]);
    let (button, help) = frame(app, vec![]);
    assert!(help.shapes.iter().any(
        |s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("unchanged network"))
    ));
    button.request_focus();
    frame(
        app,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert_eq!(app.analysis.running, Some(AnalysisKindUi::GroupOutage));
    assert!(!frame(app, vec![]).0.enabled());
}

#[test]
fn leaving_experimental_mode_closes_its_tools_and_reports_hidden_settings() {
    use crate::app::InterfaceMode;
    let ctx = egui::Context::default();
    let mut app = RidgeCastApp::prepare_test_desktop(&ctx);
    app.stop_calculations();
    app.set_interface_mode(InterfaceMode::Experimental, &ctx);
    assert!(app.experimental_enabled());
    app.channel_planner.open = true;
    app.portfolios.open = true;
    app.field_log.open = true;
    app.waev_comparison.open = true;
    app.analysis.outage.open = true;
    app.packet_delivery.open_traffic(None, &app.mesh);
    assert!(app.packet_delivery.traffic_active());

    app.set_interface_mode(InterfaceMode::Advanced, &ctx);
    assert!(!app.analysis.outage.open);
    for kind in [
        AnalysisKindUi::RadioCheck,
        AnalysisKindUi::NMinusOneSweep,
        AnalysisKindUi::GroupOutage,
        AnalysisKindUi::NodeFailure,
    ] {
        assert!(kind.is_experimental(), "{}", kind.title());
        assert!(kind.title().contains("experimental"), "{}", kind.title());
    }

    assert!(!app.experimental_enabled());
    assert!(!app.channel_planner.open);
    assert!(!app.portfolios.open);
    assert!(!app.field_log.open);
    assert!(!app.waev_comparison.open);
    assert!(!app.packet_delivery.traffic_active());

    assert!(!app.uses_experimental_settings());
    let mut node =
        app.mesh
            .nodes()
            .next()
            .cloned()
            .unwrap_or_else(|| crate::graph::models::NodeProfile {
                id: 1,
                ..Default::default()
            });
    node.radio.frequency_hz = Some(440_000_000);
    app.mesh.add_node(node);
    assert!(app.uses_experimental_settings());
}
