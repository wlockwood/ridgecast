use super::routes::{PacketRoutes, RouteNames, RouteSelection, show_routes_tab};
use super::window::show_target_rx_radio_controls;
use super::worker::{accumulate_coverage_hexes, point_repeaters};
use super::{
    EndpointMode, PacketDeliveryContext, PacketDeliveryRunConfig, PacketDeliveryScope,
    PacketDeliveryState, PacketDeliveryUiResult, PacketMapInteraction, PacketWorkerMessage,
    PasteTarget, build_csv_report,
};
use crate::analysis::builder::SnapshotOptions;
use crate::analysis::jobs::CancellationToken;
use crate::analysis::packet_delivery::NodeDeliveryRow;
use crate::analysis::packet_delivery::routes::{
    PacketRoute, PacketRouteGraph, PacketRouteList, RouteEndpoint,
};
use crate::analysis::packet_delivery::{
    HexelDeliveryOptions, PacketOriginInput, RelayReachabilityResult, evaluate_hexel_delivery,
    hop_probability,
};
use crate::app::coverage_workspace::default_test_node;
use crate::app::test_frame::RunTestFrame;
use crate::engine::ambient_noise::AmbientNoiseConfig;
use crate::engine::landcover::LandCoverConfig;
use crate::engine::propagation::PropagationSettings;
use crate::engine::terrain::TerrainManager;
use crate::graph::models::{NodeProfile, NodeType, ShortnameSettings};
use crate::graph::routing::MeshNetwork;
use crate::jobs::HexCell;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};

mod simulation_workflow;

#[test]
fn packet_probability_overlay_needs_opt_in_and_matching_open_result() {
    exercise_probability_overlay(false);
}

#[test]
fn simulation_desktop_generation() {
    exercise_probability_overlay(true);
}

fn exercise_probability_overlay(switch_tabs: bool) {
    let mesh = MeshNetwork::new();
    let temp = tempfile::tempdir().unwrap();
    let terrain = Arc::new(TerrainManager::with_config(
        Some(temp.path().to_path_buf()),
        Default::default(),
    ));
    let mut state = PacketDeliveryState {
        open: true,
        scope: PacketDeliveryScope::TargetCircle,
        ..Default::default()
    };
    state.set_origin_point(47.0, -122.0);
    state.set_circle(47.02, -122.0, 500.0);
    let circle = state.display_circle();
    let context = PacketDeliveryContext {
        mesh: &mesh,
        terrain: &terrain,
        worldcover_revision: 0,
        population_identity: [0; 32],
        propagation: &PropagationSettings::default(),
        coverage_range_m: 500.0,
        land_cover: &LandCoverConfig::default(),
        test_node: &default_test_node(),
    };
    let summary = evaluate_hexel_delivery(
        &[],
        50.0,
        &RelayReachabilityResult::test_report(Vec::new(), HashMap::new()),
        &HashMap::new(),
        &HexelDeliveryOptions {
            prob_model: state.probability_model(),
            minimum_margin_db: 0.0,
            minimum_success_prob: 0.0,
            circle,
        },
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(!summary.overlay_cells.is_empty());
    state.publish_result(PacketDeliveryUiResult {
        config: PacketDeliveryRunConfig {
            scope: state.scope,
            topology_revision: mesh.topology_revision(),
            terrain: Arc::downgrade(&terrain),
            terrain_revision: terrain.configuration_revision(),
            worldcover_revision: context.worldcover_revision,
            population_identity: context.population_identity,
            propagation: PropagationSettings::default(),
            frequency_mhz: mesh.frequency_mhz,
            minimum_margin_db: 0.0,
            minimum_success_prob: 0.0,
            prob_model: state.probability_model(),
            origin: PacketOriginInput::VirtualMapPoint {
                lat: 47.0,
                lon: -122.0,
                display_name: "Origin".into(),
            },
            origin_coords: (47.0, -122.0),
            origin_tx_power_dbm: 22.0,
            origin_gain_dbi: 0.0,
            origin_height_agl_m: 1.5,
            target_point: None,
            target_node_id: None,
            circle,
            include_direct_path: true,
            coverage_range_m: 500.0,
            land_cover: LandCoverConfig::default(),
            ambient_noise: AmbientNoiseConfig::default(),
            used_coverage_test_radio: true,
            captured_test_node: context.test_node.clone(),
            virtual_origin_radio: state.virtual_origin_radio().cloned(),
            custom_target_radio: state.custom_target_radio().cloned(),
            requested_grid_radius_m: state.requested_grid_radius_m(),
        },
        ingress: Vec::new(),
        reachability: RelayReachabilityResult::test_report(Vec::new(), HashMap::new()),
        point_outcome: None,
        hex_summary: Some(summary),
        routes: None,
        warnings: Vec::new(),
        duration_ms: 0,
        csv_report: Arc::new(String::new()),
        json_report: Arc::new(String::new()),
    });
    assert!(state.active_overlay(context).is_none());
    state.show_overlay = true;
    assert!(state.active_overlay(context).is_some());
    if switch_tabs {
        let analytical = state.current_result(context).unwrap().clone();
        state.simulation.active = true;
        assert!(state.active_overlay(context).is_none());
        let sim = &mut state.simulation;
        let (old, token) = sim.begin();
        let late = simulation_workflow::study(simulation_workflow::draft());
        sim.stop();
        assert!(token.check().is_err());
        let (_, token) = sim.begin();
        let (replacement_generation, _) = sim.begin();
        assert!(token.check().is_err());
        let fresh = simulation_workflow::study(simulation_workflow::draft());
        sim.finish(replacement_generation, Ok(fresh));
        let accepted = sim.visible.clone().unwrap();
        sim.finish(old, Ok(late));
        assert!(Arc::ptr_eq(&accepted, sim.visible.as_ref().unwrap()));
        sim.active = false;
        assert!(Arc::ptr_eq(
            &analytical,
            state.current_result(context).unwrap()
        ));
        assert!(state.active_overlay(context).is_some());
    }
    let other_terrain = Arc::new((*terrain).clone());
    assert!(
        state
            .active_overlay(PacketDeliveryContext {
                terrain: &other_terrain,
                ..context
            })
            .is_none()
    );
    state.minimum_margin_db = 3.0;
    assert!(
        state.active_overlay(context).is_none(),
        "changed fade-margin cutoff"
    );
    state.minimum_margin_db = 0.0;
    state.minimum_success_percent = 20.0;
    assert!(
        state.active_overlay(context).is_none(),
        "changed minimum hop success"
    );
    state.minimum_success_percent = 0.0;
    let original_radio = state.origin_radio.clone();
    state.origin_radio.tx_power_dbm = Some(10.0);
    assert!(
        state.active_overlay(context).is_none(),
        "changed origin radio"
    );
    state.origin_radio = original_radio;
    state.use_coverage_test_radio_for_target = false;
    assert!(
        state.active_overlay(context).is_none(),
        "changed target radio source"
    );
    state.use_coverage_test_radio_for_target = true;
    state.hex_resolution_m = 100.0;
    assert!(
        state.active_overlay(context).is_none(),
        "changed coverage grid"
    );
    state.hex_resolution_m = 50.0;
    assert!(state.active_overlay(context).is_some());

    state.scope = PacketDeliveryScope::SingleTargetPoint;
    assert!(state.active_overlay(context).is_none());
    state.scope = PacketDeliveryScope::TargetCircle;
    state.set_circle(47.02, -122.0, 1000.0);
    assert!(state.active_overlay(context).is_none());
    state.set_circle(47.02, -122.0, 500.0);
    state.close_window();
    assert!(state.active_overlay(context).is_none());
    assert!(state.last_result.is_some());
    assert!(state.display_circle().is_some());
    state.open = true;
    assert!(state.active_overlay(context).is_none());
    state.show_overlay = true;
    state.clear_test_points();
    assert!(state.active_overlay(context).is_none());
    assert!(state.last_result.is_none());
    assert!(!state.prefill_pending);
}

#[test]
fn point_repeaters_exclude_the_direct_origin_and_target() {
    let reachability = RelayReachabilityResult::test_report(
        [(1, 1.0), (2, 0.75), (3, 0.5), (4, 0.0)]
            .into_iter()
            .map(|(node_id, total_rx_prob)| NodeDeliveryRow {
                node_id,
                node_ix: 0,
                display_name: format!("Relay {node_id}"),
                node_type: NodeType::Repeater,
                can_relay: true,
                is_origin_node: node_id == 1,
                direct_ingress_prob: 0.0,
                total_rx_prob,
                direct_margin_db: None,
                direct_distance_m: 0.0,
                best_hop_count: Some(2),
                exact_reachability: true,
            })
            .collect(),
        HashMap::from([(1, 1.0), (2, 0.75), (3, 0.5)]),
    );
    assert_eq!(
        point_repeaters(&reachability, Some(1), Some(3)),
        [(2, 0.75), (4, 0.0)]
    );
}

#[test]
fn changing_scope_or_endpoint_mode_disarms_inactive_map_tools() {
    let mut state = PacketDeliveryState {
        open: true,
        scope: PacketDeliveryScope::SingleTargetPoint,
        map_interaction: PacketMapInteraction::PickTargetPoint,
        ..Default::default()
    };
    assert_eq!(
        state.active_map_interaction(),
        PacketMapInteraction::PickTargetPoint
    );
    state.scope = PacketDeliveryScope::NetworkWide;
    assert_eq!(state.active_map_interaction(), PacketMapInteraction::None);
    assert!(!state.accepts_paste(PasteTarget::TargetPoint));
    state.map_interaction = PacketMapInteraction::PickOrigin;
    state.origin_mode = EndpointMode::ExistingNode;
    assert_eq!(state.active_map_interaction(), PacketMapInteraction::None);
    state.scope = PacketDeliveryScope::TargetCircle;
    state.map_interaction = PacketMapInteraction::DrawTargetCircle {
        center: None,
        dragging: false,
    };
    assert_ne!(state.active_map_interaction(), PacketMapInteraction::None);
    state.close_window();
    assert_eq!(state.active_map_interaction(), PacketMapInteraction::None);
}

#[test]
fn streamed_coverage_chunks_are_all_kept_after_the_empty_finish_update() {
    let cell = |lat: f64| HexCell {
        polygon: vec![(lat, -122.0), (lat, -121.99), (lat + 0.01, -122.0)],
        color_rgba: (0, 0, 0, 0),
        snr_db: 0.0,
        unavailable_offline: false,
        best_unit: None,
    };
    // A coverage run streams chunks, then finishes with no cells of its own.
    let updates = [
        vec![cell(47.0), cell(47.1)],
        vec![cell(47.2)],
        Vec::new(), // finishing update
    ];
    let mut collected = Vec::new();
    for chunk in updates {
        accumulate_coverage_hexes(&mut collected, chunk);
    }
    assert_eq!(collected.len(), 3);
    assert_eq!(collected[2].polygon[0].0, 47.2);
}

#[test]
fn packet_worker_disconnect_ends_the_run() {
    let (sender, receiver) = mpsc::channel();
    let mut state = PacketDeliveryState {
        running: true,
        progress: Some((1, 2)),
        rx: Some(receiver),
        cancel: Some(CancellationToken::new()),
        ..Default::default()
    };
    let ctx = egui::Context::default();
    state.poll_worker(&ctx);
    assert!(state.running);
    drop(sender);
    state.poll_worker(&ctx);
    assert!(!state.running);
    assert!(state.error.is_some());
    assert!(state.progress.is_none());
    assert!(state.rx.is_none());
}

#[test]
fn clearing_packet_test_points_cancels_inflight_work_and_preserves_settings() {
    let mut state = PacketDeliveryState {
        maximum_success_percent: 96.0,
        scope: PacketDeliveryScope::TargetCircle,
        origin_node_id: Some(1),
        target_node_id: Some(2),
        running: true,
        show_overlay: true,
        ..Default::default()
    };
    state.set_origin_point(47.0, -122.0);
    state.set_target_point(47.01, -122.0);
    state.set_circle(47.02, -122.0, 500.0);
    state.map_interaction = PacketMapInteraction::PickTargetPoint;
    let token = CancellationToken::new();
    state.cancel = Some(token.clone());
    state.cov_cancel_flag.store(7, Ordering::Relaxed);
    let (run_tx, run_rx) = mpsc::channel();
    state.rx = Some(run_rx);
    let (paste_tx, paste_rx) = mpsc::channel();
    state.clipboard_paste_rx = Some(paste_rx);

    state.clear_test_points();
    assert!(token.is_canceled());
    assert_eq!(state.cov_cancel_flag.load(Ordering::Relaxed), 0);
    assert!(run_tx.send(PacketWorkerMessage::Canceled).is_err());
    assert!(
        paste_tx
            .send((PasteTarget::Origin, Ok((47.0, -122.0))))
            .is_err()
    );
    assert!(state.parsed_origin_point().is_err());
    assert!(state.parsed_target_point().is_err());
    assert!(state.parsed_circle().is_err());
    assert_eq!(state.origin_node_id, None);
    assert_eq!(state.target_node_id, None);
    assert_eq!(state.map_interaction, PacketMapInteraction::None);
    assert!(!state.show_overlay);
    assert!(!state.running);
    assert_eq!(state.maximum_success_percent, 96.0);
    assert_eq!(state.scope, PacketDeliveryScope::TargetCircle);
}

#[test]
fn packet_delivery_default_limits_high_margin_hops() {
    use crate::analysis::builder::build_snapshot;
    use crate::graph::models::DirectedLink;

    let model = PacketDeliveryState::default().probability_model();
    let mut mesh = MeshNetwork::new();
    for id in [1, 2] {
        mesh.add_node(NodeProfile {
            id,
            ..Default::default()
        });
    }
    mesh.add_link(DirectedLink {
        source_id: 1,
        target_id: 2,
        path_loss_db: 70.0,
        snr_db: 35.0,
        rsl_dbm: -55.0,
        receiver_noise: None,
        provenance: Default::default(),
    });
    let (snapshot, _) = build_snapshot(
        &mesh,
        &SnapshotOptions {
            success_model: model,
            ..Default::default()
        },
    );
    let endpoint_hop = f64::from(hop_probability(model, 35.0, 0.0));
    let mesh_hop = f64::from(snapshot.edges[0].success_probability);
    assert!((endpoint_hop * mesh_hop * endpoint_hop - 0.970299).abs() < 1e-6);
    assert_eq!(hop_probability(model, 3.0, 0.0), 0.5);
}

#[test]
fn state_coordinate_and_circle_helpers_round_trip() {
    let mut state = PacketDeliveryState::default();
    state.set_origin_point(47.60621, -122.33207);
    let (olat, olon) = state.parsed_origin_point().unwrap();
    assert!((olat - 47.60621).abs() < 1e-5);
    assert!((olon - -122.33207).abs() < 1e-5);

    state.set_circle(47.62, -122.35, 1500.0);
    let (clat, clon, rad) = state.parsed_circle().unwrap();
    assert!((clat - 47.62).abs() < 1e-5);
    assert!((clon - -122.35).abs() < 1e-5);
    assert!((rad - 1500.0).abs() < 1e-3);
}

#[test]
fn csv_report_escapes_names_and_emits_sections() {
    let reach = RelayReachabilityResult::test_report(
        vec![NodeDeliveryRow {
            node_ix: 0,
            node_id: 7,
            display_name: "Ridge, Peak \"A\"".to_string(),
            node_type: NodeType::Repeater,
            can_relay: true,
            is_origin_node: false,
            direct_ingress_prob: 0.75,
            total_rx_prob: 0.85,
            direct_margin_db: Some(4.2),
            direct_distance_m: 1200.0,
            best_hop_count: Some(1),
            exact_reachability: true,
        }],
        HashMap::from([(7, 0.85)]),
    );
    let csv = build_csv_report(&reach, None, None);
    assert!(csv.contains("\"Ridge, Peak \"\"A\"\"\""));
    assert!(csv.contains("85.00"));
}

#[test]
fn scope_tooltips_and_guide_route_are_populated() {
    for scope in [
        PacketDeliveryScope::NetworkWide,
        PacketDeliveryScope::SingleTargetPoint,
        PacketDeliveryScope::TargetCircle,
    ] {
        assert!(!scope.tooltip().trim().is_empty());
    }
    let ctx = egui::Context::default();
    let mut state = PacketDeliveryState::default();
    ctx.run_test_frame(egui::RawInput::default(), |ui| {
        show_target_rx_radio_controls(ui, &mut state);
    });
}

#[test]
fn packet_route_panes_render_ranked_and_filter_from_either_side() {
    use crate::analysis::fixtures::{SnapshotBuilder, any_link};
    use crate::analysis::packet_delivery::routes::{PacketRouteHop, RouteExit};

    let cancel = CancellationToken::new();
    let graph = PacketRouteGraph::new(
        &SnapshotBuilder::with_nodes(0).build(),
        &any_link(),
        &RelayReachabilityResult::test_report(Vec::new(), HashMap::new()),
        None,
        &[],
        &[] as &[RouteExit],
        &cancel,
    )
    .unwrap();
    let endpoint = |node_id, name: &str, probability| RouteEndpoint {
        node_id,
        name: name.to_owned(),
        hop_probability: 0.9,
        delivery_probability: probability,
    };
    let path = |repeaters, label: &str, probability| {
        Arc::new(PacketRoute {
            repeaters,
            label: label.to_owned(),
            probability,
            target: (47.0, -122.0),
            hops: vec![
                PacketRouteHop {
                    margin_db: 8.0,
                    probability: 0.9
                };
                3
            ],
        })
    };
    let routes = PacketRoutes {
        graph: Arc::new(graph),
        entries: vec![
            endpoint(1, "North Ridge", 0.72),
            endpoint(2, "South Ridge", 0.50),
        ],
        exits: vec![
            endpoint(3, "East Hill", 0.72),
            endpoint(4, "West Hill", 0.50),
        ],
        all: PacketRouteList {
            paths: vec![
                path(vec![1, 3], "North Ridge → East Hill", 0.72),
                path(vec![2, 4], "South Ridge → West Hill", 0.50),
            ],
            direct: Some(path(Vec::new(), "Direct delivery", 0.98)),
            limited: false,
        },
    };
    let mut mesh = MeshNetwork::new();
    for (id, full, short) in [
        (1, "North Ridge", "NRdg"),
        (2, "South Ridge", "SRdg"),
        (3, "East Hill", "EHill"),
        (4, "West Hill", "WHill"),
    ] {
        mesh.add_node(NodeProfile {
            id,
            name: full.into(),
            shortname: Some(short.into()),
            ..Default::default()
        });
    }
    let shortname = ShortnameSettings::default();
    let ctx = egui::Context::default();
    let mut selection = RouteSelection::default();
    let mut render = |events| {
        ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(750.0, 400.0),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    show_routes_tab(
                        ui,
                        &routes,
                        &mut selection,
                        PacketDeliveryScope::SingleTargetPoint,
                        RouteNames {
                            mesh: &mesh,
                            settings: &shortname,
                        },
                    );
                });
            },
        )
    };
    let label_pos = |output: &egui::FullOutput, label: &str| {
        output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == label => {
                Some(text.pos + egui::vec2(4.0, 4.0))
            }
            _ => None,
        })
    };
    let click = |pos| {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    };
    render(Vec::new());
    let frame = render(Vec::new());
    let x = |label| label_pos(&frame, label).unwrap().x;
    assert!(x("Entry repeaters") < x("Between paths") && x("Between paths") < x("Exit repeaters"));
    assert!(
        x("Exit repeaters") - x("Between paths")
            > 1.75 * (x("Between paths") - x("Entry repeaters"))
    );
    assert!(frame.shapes.iter().any(|shape| matches!(
        &shape.shape, egui::Shape::Text(text)
            if text.galley.text() == "  72%  NRdg → EHill"
                && text.galley.job.sections[0].format.font_id.family == egui::FontFamily::Monospace
    )));
    assert!(label_pos(&frame, "  98%  Direct delivery").is_some());
    let south = label_pos(&frame, "  50%  SRdg").unwrap();
    render(click(south));
    let filtered = render(Vec::new());
    assert!(label_pos(&filtered, "  72%  NRdg → EHill").is_none());
    assert!(label_pos(&filtered, "  50%  SRdg → WHill").is_some());
    assert!(label_pos(&filtered, "  98%  Direct delivery").is_none());
    let east = label_pos(&filtered, "  72%  EHill").unwrap();
    render(click(east));
    let filtered = render(Vec::new());
    assert!(label_pos(&filtered, "No matching delivery paths.").is_some());
}
