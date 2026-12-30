use super::*;
use crate::app::link_profile_jobs::{
    HeightSolveRequest, ProfileJobToken, search_step, solve_request_matches,
};
use crate::app::test_frame::RunTestFrame;
use crate::app::units::UnitSystem;
use crate::link_profile::{ProfileDiagnosticsRequest, ProfileSnapshot, analyze_profile};
use std::sync::Arc;

pub(crate) fn fixture() -> (tempfile::TempDir, Arc<ProfileSnapshot>) {
    let (scratch, mut input, terrain, land_cover) = crate::link_eval::preparation_tests::fixture();
    input.source.name = "Same long site name with an antenna on the hillside".into();
    input.target.name = input.source.name.clone();
    input.target.lon += 0.03;
    input.source.antenna_height_agl = 10.;
    input.target.antenna_height_agl = 10.;
    let evaluation = crate::link_eval::evaluate_link_profile_with_settings(
        &input.source,
        &input.target,
        input.frequency_mhz,
        &terrain,
        &land_cover,
        &input.land_cover,
        &input.propagation,
    )
    .unwrap();
    let endpoints = [input.source.clone(), input.target.clone()];
    let geometry = analyze_profile(
        ProfileDiagnosticsRequest {
            evaluation: &evaluation,
            endpoints: &endpoints,
            configured_heights_m: [10., 10.],
        },
        &|| false,
    )
    .unwrap();
    let ambient_noise = Default::default();
    let budgets = crate::engine::download_tracker::with_cached_downloads_only(|| {
        crate::engine::path_budget::build_directional_budgets(
            &evaluation,
            &endpoints,
            crate::engine::path_budget::BudgetContext {
                land_cover: &land_cover,
                population: None,
                ambient_noise: &ambient_noise,
                reference: crate::engine::path_budget::ReferenceLevel::NoiseFloor,
                canceled: &|| false,
            },
        )
    });
    assert_eq!(
        land_cover
            .download_attempts
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "synthetic link profiles must not request land-cover tiles"
    );
    (
        scratch,
        Arc::new(ProfileSnapshot {
            input,
            terrain_config: terrain.config(),
            ambient_noise,
            evaluation: Arc::new(evaluation),
            geometry,
            budgets,
            surface_classes: vec![0],
        }),
    )
}
fn request(snapshot: Arc<ProfileSnapshot>) -> HeightSolveRequest {
    let identity = crate::app::LinkEvaluationIdentity {
        document_epoch: 1,
        authored_revision: 0,
        propagation: snapshot.input.propagation.clone(),
        land_cover: snapshot.input.land_cover.clone(),
        ambient_noise: snapshot.ambient_noise.clone(),
        frequency_mhz: snapshot.input.frequency_mhz,
        source: snapshot.input.source.clone(),
        target: snapshot.input.target.clone(),
    };
    HeightSolveRequest {
        token: ProfileJobToken {
            identity,
            generation: 2,
        },
        snapshot,
        params: crate::solve_height::SolveHeightParams {
            endpoints: crate::solve_height::SolveHeightEndpoints::Source,
            target: crate::solve_height::SolveHeightTarget::Fresnel60,
            max_height_m: 50.,
            effective_noise_or_sens: -110.,
        },
    }
}
fn text_shapes(output: &egui::FullOutput) -> Vec<String> {
    output
        .shapes
        .iter()
        .filter_map(|shape| {
            if let egui::Shape::Text(text) = &shape.shape {
                Some(text.galley.text().to_owned())
            } else {
                None
            }
        })
        .collect()
}

fn click_profile_control(
    ctx: &egui::Context,
    snapshot: &ProfileSnapshot,
    state: &mut ProfileUiState,
    solve: &mut crate::solve_height::SolveHeightState,
    label: &str,
) -> window::ProfileWindowActions {
    let raw = || egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1100., 900.),
        )),
        ..Default::default()
    };
    let mut output = None;
    for _ in 0..3 {
        output = Some(ctx.run_test_frame(raw(), |ui| {
            window::render_ready(
                ui,
                snapshot,
                state,
                solve,
                None,
                window::ProfileAccess::Editable,
                UnitSystem::Metric,
            );
        }));
    }
    let point = output
        .unwrap()
        .shapes
        .iter()
        .find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text().contains(label) => {
                Some(text.pos + text.galley.size() * 0.5)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing control {label}"));
    let mut actions = None;
    for pressed in [true, false] {
        ctx.run_test_frame(
            egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(point),
                    egui::Event::PointerButton {
                        pos: point,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..raw()
            },
            |ui| {
                actions = Some(window::render_ready(
                    ui,
                    snapshot,
                    state,
                    solve,
                    None,
                    window::ProfileAccess::Editable,
                    UnitSystem::Metric,
                ));
            },
        );
    }
    actions.unwrap()
}

#[test]
fn link_profile_controls_navigate_distinct_clearance_samples_and_open_heights() {
    let (_scratch, snapshot) = fixture();
    let mut snapshot = Arc::try_unwrap(snapshot).ok().unwrap();
    snapshot.geometry.limiting_gap_index = Some(1);
    snapshot.geometry.limiting_ratio_index = Some(2);
    let ctx = egui::Context::default();
    let mut state = ProfileUiState::default();
    let mut solve = Default::default();
    let actions = click_profile_control(
        &ctx,
        &snapshot,
        &mut state,
        &mut solve,
        "Go to limiting obstruction",
    );
    assert_eq!(actions.select_sample, Some(1));
    assert_eq!(state.selected_sample, Some(1));
    let actions = click_profile_control(
        &ctx,
        &snapshot,
        &mut state,
        &mut solve,
        "Go to minimum ratio",
    );
    assert_eq!(actions.select_sample, Some(2));
    assert_eq!(state.selected_sample, Some(2));
    click_profile_control(
        &ctx,
        &snapshot,
        &mut state,
        &mut solve,
        "Compare antenna heights",
    );
    assert_eq!(state.tab, InspectorTab::Heights);
}

#[test]
fn link_profile_layer_drawer_starts_closed_and_opens_with_a_button() {
    let (_scratch, snapshot) = fixture();
    let ctx = egui::Context::default();
    let mut state = ProfileUiState::default();
    let mut solve = Default::default();
    assert!(!state.legend_open);
    assert!(!state.landcover_colors);
    click_profile_control(&ctx, &snapshot, &mut state, &mut solve, "Legend & layers");
    assert!(state.legend_open);
    assert!(!state.landcover_colors);
}

#[test]
fn link_profile_long_marker_labels_do_not_overlap() {
    let (_scratch, snapshot) = fixture();
    let ctx = egui::Context::default();
    let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
        let transform = egui_plot::PlotTransform::new(
            egui::Rect::from_min_size(egui::pos2(10., 100.), egui::vec2(400., 200.)),
            egui_plot::PlotBounds::from_min_max(
                [-100., 90.],
                [snapshot.evaluation.distance_m + 100., 120.],
            ),
            [false, false],
        );
        annotations::paint_endpoint_markers(
            ui,
            &transform,
            plot::ProfileFrame {
                path_length_m: snapshot.evaluation.distance_m,
                flatten: true,
            },
            &snapshot.geometry.endpoints,
        );
    });
    let labels: Vec<_> = output
        .shapes
        .iter()
        .filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text)
                if text.galley.text().starts_with("A ·")
                    || text.galley.text().starts_with("B ·") =>
            {
                Some(egui::Rect::from_min_size(text.pos, text.galley.size()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(labels.len(), 2);
    assert!(
        !labels[0].intersects(labels[1]),
        "The two endpoint names must fit separate parts of the plot: {labels:?}"
    );
}

#[test]
fn link_profile_both_height_goals_have_radio_affordances() {
    let (_scratch, snapshot) = fixture();
    let ctx = egui::Context::default();
    let mut solve = Default::default();
    let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
        heights::show_heights(ui, &snapshot, &mut solve, None, UnitSystem::Metric, true);
    });
    for label in ["60% Fresnel clearance", "Forward margin: A → B"] {
        let text = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == label => Some(text),
                _ => None,
            })
            .unwrap();
        let center = text.pos + text.galley.size() * 0.5;
        assert!(output.shapes.iter().any(|shape| matches!(&shape.shape,egui::Shape::Circle(circle) if (circle.center.y-center.y).abs()<4. && circle.center.x<text.pos.x && text.pos.x-circle.center.x<30.)),"{label} must have a visible radio circle");
    }
}

#[test]
fn link_profile_toolbar_wraps_inside_narrow_windows() {
    for width in [260., 320.] {
        for running in [false, true] {
            let ctx = egui::Context::default();
            let mut bounds = egui::Rect::NOTHING;
            let mut output = None;
            for _ in 0..4 {
                output = Some(ctx.run_test_frame(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(800., 800.),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        bounds = egui::Window::new("Link Profile")
                            .default_size(egui::vec2(width, 650.))
                            .show(ui.ctx(), |ui| {
                                window::show_toolbar(ui, true, false, running);
                            })
                            .unwrap()
                            .response
                            .rect;
                    },
                ));
            }
            assert!(
                bounds.width() <= width + 14.,
                "Actions must wrap rather than grow the window: {bounds:?}"
            );
            for shape in &output.unwrap().shapes {
                if let egui::Shape::Text(text) = &shape.shape
                    && [
                        "Close",
                        "Guide",
                        "Export…",
                        "Refresh profile",
                        "Cancel preparation",
                    ]
                    .contains(&text.galley.text())
                {
                    assert!(
                        bounds
                            .contains_rect(egui::Rect::from_min_size(text.pos, text.galley.size())),
                        "Action must stay inside the window: {}",
                        text.galley.text()
                    );
                }
            }
        }
    }
}

#[test]
fn link_profile_can_copy_csv_from_the_toolbar_in_basic_and_advanced() {
    use crate::app::{InterfaceLevel, ui::interface_level::with_level};

    for level in [InterfaceLevel::Advanced, InterfaceLevel::Basic] {
        let ctx = egui::Context::default();
        let run_frame = |events| {
            let mut actions = None;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(720.0, 360.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    actions = Some(with_level(level, || {
                        window::show_toolbar(ui, true, false, false)
                    }));
                },
            );
            (output, actions.unwrap())
        };

        let center = |output: &egui::FullOutput, label| {
            output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        Some(text.pos + text.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("Missing {label} in {level:?}"))
        };
        let click = |pos, pressed| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        let (output, _) = run_frame(Vec::new());
        let export = center(&output, "Export…");
        let _ = run_frame(click(export, true));
        let _ = run_frame(click(export, false));
        let (output, _) = run_frame(Vec::new());
        let copy = center(&output, "Copy profile CSV");
        let _ = center(&output, "Copy frozen inputs");
        let _ = run_frame(click(copy, true));
        let (_, actions) = run_frame(click(copy, false));
        assert!(
            actions.copy_csv,
            "Copy profile CSV should work in {level:?}"
        );
    }
}

#[test]
fn link_profile_expanded_layers_are_scroll_reachable_in_a_wide_short_view() {
    let (_scratch, snapshot) = fixture();
    let ctx = egui::Context::default();
    let mut state = ProfileUiState {
        legend_open: true,
        ..Default::default()
    };
    let mut solve = Default::default();
    let mut output = None;
    for frame in 0..12 {
        let events = if frame == 4 {
            vec![
                egui::Event::PointerMoved(egui::pos2(20., 50.)),
                egui::Event::MouseWheel {
                    phase: egui::TouchPhase::Move,
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0., -1000.),
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        } else {
            vec![]
        };
        output = Some(ctx.run_test_frame(
            egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1100., 650.),
                )),
                ..Default::default()
            },
            |ui| {
                window::show_toolbar(ui, true, false, false);
                window::render_scrollable(
                    ui,
                    &snapshot,
                    &mut state,
                    &mut solve,
                    None,
                    window::ProfileAccess::Editable,
                    UnitSystem::Metric,
                );
            },
        ));
    }
    let output = output.unwrap();
    assert!(output.shapes.iter().any(|shape| matches!(&shape.shape,egui::Shape::Text(text) if text.galley.text()=="Land-cover colors" && shape.clip_rect.contains(text.pos+text.galley.size()*0.5))),"The last layer checkbox must be reachable inside the scroll viewport");
}

#[test]
fn link_profile_hierarchy_separates_geometry_margins_and_layers() {
    let (_scratch, mut snapshot) = fixture();
    let snapshot = Arc::get_mut(&mut snapshot).unwrap();
    snapshot.budgets = [
        Err("Missing receiver reference".into()),
        Err("Missing receiver reference".into()),
    ];
    let ctx = egui::Context::default();
    let mut state = ProfileUiState {
        inspector_open: false,
        ..Default::default()
    };
    let mut solve = Default::default();
    let output = ctx.run_test_frame(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100., 760.),
            )),
            ..Default::default()
        },
        |ui| {
            window::render_ready(
                ui,
                snapshot,
                &mut state,
                &mut solve,
                None,
                window::ProfileAccess::Editable,
                UnitSystem::Metric,
            );
        },
    );
    let text = text_shapes(&output).join("\n");
    assert!(text.contains("Path clearance"));
    assert!(text.contains("Predicted margin"));
    assert!(text.contains("Unknown"));
    assert!(text.contains("Legend & layers"));
    assert!(
        !text.contains("Sea-level reference"),
        "Unchecked layers belong in the collapsed controls, not the active key"
    );
}

#[test]
fn link_profile_workbench_keeps_labels_and_legend_without_inspector() {
    let (_scratch, snapshot) = fixture();
    let ctx = egui::Context::default();
    let mut state = ProfileUiState {
        inspector_open: false,
        ..Default::default()
    };
    let mut solve = Default::default();
    let output = ctx.run_test_frame(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100., 760.),
            )),
            ..Default::default()
        },
        |ui| {
            window::render_ready(
                ui,
                &snapshot,
                &mut state,
                &mut solve,
                None,
                window::ProfileAccess::Editable,
                UnitSystem::Metric,
            );
        },
    );
    let text = text_shapes(&output).join("\n");
    assert!(text.contains("A · Same long site"));
    assert!(text.contains("B · Same long site"));
    assert!(text.contains("Ground terrain"));
    assert!(text.contains("Line of sight"));
    assert!(text.contains("60% Fresnel boundary"));
    assert!(text.contains("above ground"));
}
#[test]
fn link_profile_workbench_responsive_units_and_dpi() {
    let (_scratch, snapshot) = fixture();
    for size in [
        egui::vec2(1100., 760.),
        egui::vec2(700., 650.),
        egui::vec2(600., 400.),
    ] {
        for units in [UnitSystem::Metric, UnitSystem::UsCustomary] {
            let ctx = egui::Context::default();
            ctx.set_pixels_per_point(2.);
            let mut state = ProfileUiState::default();
            let mut solve = Default::default();
            let output = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                    ..Default::default()
                },
                |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        window::render_ready(
                            ui,
                            &snapshot,
                            &mut state,
                            &mut solve,
                            None,
                            window::ProfileAccess::Editable,
                            units,
                        );
                    });
                },
            );
            assert!(
                output
                    .shapes
                    .iter()
                    .all(|shape| shape.clip_rect.is_finite())
            );
            let text = text_shapes(&output).join("\n");
            assert!(text.contains("A ·"));
            assert!(text.contains("B ·"));
            assert!(text.contains("Path"));
            assert!(text.contains("Heights"));
            assert!(text.contains("Inputs"));
        }
    }
}
#[test]
fn link_profile_changed_solve_controls_invalidates_proposal() {
    let (_scratch, snapshot) = fixture();
    let request = request(snapshot);
    assert!(solve_request_matches(
        &request,
        &request.token,
        request.params
    ));
    let mut params = request.params;
    params.endpoints = crate::solve_height::SolveHeightEndpoints::Target;
    assert!(!solve_request_matches(&request, &request.token, params));
    params = request.params;
    params.max_height_m += 1.;
    assert!(!solve_request_matches(&request, &request.token, params));
    params = request.params;
    params.target = crate::solve_height::SolveHeightTarget::FadeMargin(12.);
    assert!(!solve_request_matches(&request, &request.token, params));
    let mut token = request.token.clone();
    token.generation += 1;
    assert!(!solve_request_matches(&request, &token, request.params));
}
#[test]
fn link_profile_search_step_boundaries() {
    let (_scratch, snapshot) = fixture();
    let mut params = request(snapshot).params;
    params.max_height_m = 60.;
    assert_eq!(search_step(params), 0.5);
    params.max_height_m = 60.1;
    assert_eq!(search_step(params), 1.);
    params.endpoints = crate::solve_height::SolveHeightEndpoints::BothIndependent;
    params.max_height_m = 40.;
    assert_eq!(search_step(params), 1.);
    params.max_height_m = 40.1;
    assert_eq!(search_step(params), 2.);
}
#[test]
fn link_profile_export_physical_values_survive_projection() {
    let (_scratch, snapshot) = fixture();
    let curved = crate::app::link_profile_jobs::profile_csv(&snapshot, false);
    let physical = crate::app::link_profile_jobs::profile_csv(&snapshot, true);
    assert_eq!(
        curved.lines().next(),
        Some(
            "distance_m,ground_elevation_m,clutter_height_m,surface_elevation_m,land_cover_class,drawn_ground_m"
        )
    );
    let mut changed = false;
    for (a, b) in curved.lines().skip(1).zip(physical.lines().skip(1)) {
        let a: Vec<_> = a.split(',').collect();
        let b: Vec<_> = b.split(',').collect();
        assert_eq!(&a[..5], &b[..5]);
        changed |= a[5] != b[5];
    }
    assert!(changed);
}
#[test]
fn link_profile_preview_preserves_current_snapshot() {
    let (_scratch, snapshot) = fixture();
    let current = snapshot.evaluation.clone();
    let request = request(snapshot.clone());
    let proposal = crate::app::link_profile_jobs::build_height_proposal(
        request,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .unwrap();
    assert!(Arc::ptr_eq(&current, &snapshot.evaluation));
    assert_eq!(snapshot.geometry.endpoints[0].configured_height_m(), 10.);
    assert_eq!(snapshot.geometry.endpoints[1].configured_height_m(), 10.);
    assert_eq!(proposal.geometry.endpoints[1].configured_height_m(), 10.);
    assert_eq!(
        proposal.request.params.endpoints,
        crate::solve_height::SolveHeightEndpoints::Source
    );
    assert!(proposal.evaluation.path_loss_db.is_finite());
}
#[test]
fn link_profile_canceled_proposal_is_rejected() {
    let (_scratch, snapshot) = fixture();
    assert!(
        crate::app::link_profile_jobs::build_height_proposal(
            request(snapshot),
            Arc::new(std::sync::atomic::AtomicBool::new(true))
        )
        .is_err()
    );
}
#[test]
fn link_profile_annotations_nearest_sample_rejects_off_path() {
    let (_scratch, snapshot) = fixture();
    let geometry = &snapshot.geometry;
    assert_eq!(annotations::sample_at_distance(geometry, -1.), None);
    assert_eq!(annotations::sample_at_distance(geometry, f64::NAN), None);
    assert_eq!(
        annotations::sample_at_distance(geometry, snapshot.evaluation.distance_m + 1.),
        None
    );
    assert_eq!(annotations::sample_at_distance(geometry, 0.), Some(0));
}

#[test]
fn link_profile_apply_uses_frozen_endpoint_mode() {
    let (_scratch, snapshot) = fixture();
    let source_id = snapshot.input.source.id;
    let target_id = snapshot.input.target.id;
    let proposal = crate::app::link_profile_jobs::build_height_proposal(
        request(snapshot),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .unwrap();
    assert!(proposal.result.solved);
    let mut mesh = crate::graph::routing::MeshNetwork::default();
    for id in [source_id, target_id] {
        mesh.add_node(crate::graph::models::NodeProfile {
            id,
            antenna_height_agl: Some(100.),
            antenna_height_reference: Some(crate::graph::models::HeightReference::Surface),
            ..Default::default()
        });
    }
    let edits = proposal.network_edits(&mesh);
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].1.id, source_id);
    assert_eq!(
        edits[0].1.antenna_height_reference,
        edits[0].0.antenna_height_reference
    );
    mesh.update_node(source_id, edits[0].1.clone());
    assert_eq!(
        mesh.get_node(target_id).unwrap().antenna_height_agl,
        Some(100.)
    );
    mesh.update_node(source_id, edits[0].0.clone());
    assert_eq!(
        mesh.get_node(source_id).unwrap().antenna_height_agl,
        Some(100.)
    );
}

#[test]
fn link_profile_surface_proposal_round_trip() {
    let (_scratch, snapshot) = fixture();
    let mut snapshot = Arc::try_unwrap(snapshot).ok().unwrap();
    snapshot.input.source.antenna_height_reference = crate::graph::models::HeightReference::Surface;
    let mut evaluation = (*snapshot.evaluation).clone();
    evaluation.clutter_profile[0] = 20.;
    snapshot.evaluation = Arc::new(evaluation);
    let proposal = crate::app::link_profile_jobs::build_height_proposal(
        request(Arc::new(snapshot)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .unwrap();
    let end = &proposal.geometry.endpoints[0];
    assert_eq!(
        end.antenna_m,
        end.surface_m + proposal.result.source_height_m
    );
    assert_eq!(
        end.height_reference(),
        crate::graph::models::HeightReference::Surface
    );
    assert_eq!(
        proposal.evaluation.tx_height_m,
        20. + proposal.result.source_height_m
    );
}

#[test]
fn link_profile_reverse_budget_keeps_a_left_and_solve_ownership() {
    let (_scratch, snapshot) = fixture();
    let original_a = snapshot.geometry.endpoints[0].node.id;
    let original_b = snapshot.geometry.endpoints[1].node.id;
    let ctx = egui::Context::default();
    let mut state = ProfileUiState {
        budget_direction: 1,
        ..Default::default()
    };
    let mut solve = crate::solve_height::SolveHeightState::default();
    let original_mode = solve.endpoints;
    let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
        window::render_ready(
            ui,
            &snapshot,
            &mut state,
            &mut solve,
            None,
            window::ProfileAccess::Editable,
            UnitSystem::Metric,
        );
    });
    assert!(
        text_shapes(&output)
            .join("\n")
            .contains("Predicted margin · B → A")
    );
    assert_eq!(state.budget_direction, 1);
    assert_eq!(solve.endpoints, original_mode);
    assert_eq!(snapshot.geometry.endpoints[0].node.id, original_a);
    assert_eq!(snapshot.geometry.endpoints[1].node.id, original_b);
    assert_eq!(snapshot.geometry.samples[0].distance_from_a_m, 0.);
}

#[test]
fn link_profile_heights_reachable_with_long_names_and_unknown_margin() {
    let (_scratch, snapshot) = fixture();
    let mut snapshot = Arc::try_unwrap(snapshot).ok().unwrap();
    snapshot.budgets = [Err("Missing noise".into()), Err("Missing noise".into())];
    for units in [UnitSystem::Metric, UnitSystem::UsCustomary] {
        let ctx = egui::Context::default();
        let mut solve = crate::solve_height::SolveHeightState::default();
        let output = ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(320., 760.),
                )),
                ..Default::default()
            },
            |ui| {
                heights::show_heights(ui, &snapshot, &mut solve, None, units, true);
            },
        );
        let text = text_shapes(&output).join("\n");
        assert!(text.contains("Solve heights"));
        assert!(text.contains("60% Fresnel clearance"));
        assert!(text.contains("Forward margin Unknown"));
        assert_eq!(solve.target_mode, 0);
    }
}

#[test]
fn link_profile_summary_weaker_direction_and_independent_unknown() {
    let (_scratch, snapshot) = fixture();
    let mut snapshot = Arc::try_unwrap(snapshot).ok().unwrap();
    snapshot.budgets[0].as_mut().unwrap().budget.fade_margin_db = 20.;
    snapshot.budgets[1].as_mut().unwrap().budget.fade_margin_db = 3.;
    assert_eq!(window::weaker_direction(&snapshot), Some(1));
    snapshot.budgets[1] = Err("Reverse unavailable".into());
    assert_eq!(window::weaker_direction(&snapshot), Some(0));
    snapshot.budgets[0] = Err("Forward unavailable".into());
    assert_eq!(window::weaker_direction(&snapshot), None);
}
#[test]
fn link_profile_annotations_offscreen_caption_survives() {
    let (_scratch, snapshot) = fixture();
    let ctx = egui::Context::default();
    let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
        let transform = egui_plot::PlotTransform::new(
            egui::Rect::from_min_size(egui::pos2(10., 100.), egui::vec2(400., 200.)),
            egui_plot::PlotBounds::from_min_max([100., 0.], [200., 200.]),
            [false, false],
        );
        annotations::show_endpoint_captions(ui, &snapshot.geometry.endpoints, UnitSystem::Metric);
        annotations::paint_endpoint_markers(
            ui,
            &transform,
            plot::ProfileFrame {
                path_length_m: snapshot.evaluation.distance_m,
                flatten: true,
            },
            &snapshot.geometry.endpoints,
        );
    });
    let text = text_shapes(&output).join("\n");
    assert!(text.contains("Same long site"));
    assert!(text_shapes(&output).iter().any(|label| label == "A"));
    assert!(text_shapes(&output).iter().any(|label| label == "B"));
    assert!(
        !output
            .shapes
            .iter()
            .any(|s| matches!(&s.shape,egui::Shape::Path(p) if p.closed&&p.points.len()==3)),
        "offscreen endpoint triangles must not be pinned onto the plot border"
    );
}
#[test]
fn link_profile_independent_solve_minimum_total_tested_height() {
    let (_scratch, snapshot) = fixture();
    let mut request = request(snapshot.clone());
    request.params.endpoints = crate::solve_height::SolveHeightEndpoints::BothIndependent;
    request.params.max_height_m = 15.;
    let proposal = crate::app::link_profile_jobs::build_height_proposal(
        request,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .unwrap();
    assert!(proposal.result.solved);
    let minimum = (1..=15)
        .flat_map(|a| (1..=15).map(move |b| (a as f64, b as f64)))
        .filter(|&(a, b)| {
            crate::solve_height::calculate_clearance_ratio(
                &snapshot.evaluation,
                &snapshot.input.source,
                &snapshot.input.target,
                a,
                b,
            ) >= 0.6
        })
        .map(|(a, b)| a + b)
        .min_by(f64::total_cmp)
        .unwrap();
    assert_eq!(
        proposal.result.source_height_m + proposal.result.target_height_m,
        minimum
    );
}
#[test]
fn link_profile_fit_bounds_include_masts_with_ray_layers_off() {
    let (_scratch, snapshot) = fixture();
    let mut snapshot = Arc::try_unwrap(snapshot).ok().unwrap();
    snapshot.geometry.endpoints[0].antenna_m = 600.;
    snapshot.geometry.endpoints[1].antenna_m = 700.;
    let ctx = egui::Context::default();
    let mut state = ProfileUiState::default();
    state.layers.los = false;
    state.layers.fresnel60 = false;
    state.fit_requested = true;
    let mut id = egui::Id::NULL;
    ctx.run_test_frame(egui::RawInput::default(), |ui| {
        id = ui.make_persistent_id(egui::Id::new("link_profile_plot"));
        plot::show_plot(ui, &snapshot, &mut state, None, UnitSystem::Metric, 300.);
    });
    let memory = egui_plot::PlotMemory::load(&ctx, id).unwrap();
    assert!(
        memory.bounds().max()[1] >= 700.,
        "Fit path must include painted endpoint masts with LOS/Fresnel hidden: {:?}",
        memory.bounds()
    );
    assert!(memory.bounds().min()[0] <= 0.);
    assert!(memory.bounds().max()[0] >= snapshot.evaluation.distance_m);
    let proposal = crate::app::link_profile_jobs::build_height_proposal(
        request(Arc::new(snapshot)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .unwrap();
    let mut proposal = Arc::try_unwrap(proposal).ok().unwrap();
    proposal.geometry.endpoints[0].antenna_m = 1000.;
    state.fit_requested = true;
    ctx.run_test_frame(egui::RawInput::default(), |ui| {
        plot::show_plot(
            ui,
            &proposal.request.snapshot,
            &mut state,
            Some(&proposal),
            UnitSystem::Metric,
            300.,
        );
    });
    let memory = egui_plot::PlotMemory::load(&ctx, id).unwrap();
    assert!(
        memory.bounds().max()[1] >= 1000.,
        "Fit must also include the preview mast"
    );
}

#[test]
fn link_profile_window_width_is_stable_across_frames() {
    let (_scratch, snapshot) = fixture();
    let ctx = egui::Context::default();
    let mut state = ProfileUiState::default();
    let mut solve = crate::solve_height::SolveHeightState::default();
    let mut widths = Vec::new();
    for _frame in 0..10 {
        ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(2560., 1440.),
                )),
                ..Default::default()
            },
            |ui| {
                let screen = ui.ctx().content_rect();
                let max = (screen.size() - egui::vec2(20., 20.)).max(egui::vec2(100., 100.));
                let mut open = true;
                let window = egui::Window::new("Link Profile")
                    .id(egui::Id::new("link_profile"))
                    .open(&mut open)
                    .collapsible(false)
                    .default_size(egui::vec2(1100., 760.).min(max))
                    .min_size(egui::vec2(260., 180.).min(max))
                    .max_size(max)
                    .constrain_to(screen)
                    .resizable(true)
                    .show(ui.ctx(), |ui| {
                        window::render_ready(
                            ui,
                            &snapshot,
                            &mut state,
                            &mut solve,
                            None,
                            window::ProfileAccess::Editable,
                            UnitSystem::Metric,
                        );
                    });
                let rect = window.unwrap().response.rect;
                widths.push(rect.width());
            },
        );
    }
    assert_eq!(
        widths[0], widths[9],
        "Window width should be stable, but varied: {:?}",
        widths
    );
    assert!(
        widths[0] <= 1120.,
        "Window width should match default 1100px (+ window frame padding), but was: {}",
        widths[0]
    );
}

fn interference_identity() -> crate::app::LinkEvaluationIdentity {
    let endpoint = |id| {
        crate::graph::models::NodeProfile {
            id,
            name: format!("Site {id}"),
            lat: 0.25,
            lon: 0.30,
            ..Default::default()
        }
        .resolve(None)
    };
    crate::app::LinkEvaluationIdentity {
        document_epoch: 1,
        authored_revision: 0,
        propagation: Default::default(),
        land_cover: crate::engine::landcover::LandCoverConfig {
            enabled: false,
            ..Default::default()
        },
        ambient_noise: Default::default(),
        frequency_mhz: 915.,
        source: endpoint(90201),
        target: endpoint(90202),
    }
}

#[test]
fn desktop_interference_parity() {
    use crate::analysis::jobs::CancellationToken;
    use crate::engine::interference::{
        BackgroundPolicy::*, CoChannelInterferer, CoChannelScenario,
    };
    use crate::headless::{
        Engine,
        interference::{ScenarioRequest, run},
        link::LinkEvaluationSettings,
    };
    use ridgecast_engine::simulation::{
        EnergySlice, PowerEvidence, Tick,
        medium::{REJECTION_VERSION, Signal},
        profiles::RADIO,
    };
    use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (scratch, _, terrain, cover) = crate::link_eval::preparation_tests::fixture();
    let path = scratch
        .path()
        .join("terrain/glo30/Copernicus_DSM_COG_10_N00_00_E000_00_DEM.tif");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    TiffEncoder::new(std::fs::File::create(path).unwrap())
        .unwrap()
        .new_image::<Gray32Float>(2, 2)
        .unwrap()
        .write_data(&[100.; 4])
        .unwrap();
    let mut config = terrain.config();
    config.enable_glo30 = true;
    config.downloads_offline = true;
    terrain.update_config(config);
    let population = Arc::new(crate::engine::population::PopulationManager::with_sources(
        Some(scratch.path().join("population")),
        vec![],
    ));
    let mut identity = interference_identity();
    let node = |id| {
        crate::graph::models::NodeProfile {
            id,
            name: format!("Station {id}"),
            lat: 0.25 + 0.01 * f64::from(id),
            lon: 0.30,
            ..Default::default()
        }
        .resolve(None)
    };
    identity.source = node(1);
    identity.target = node(2);
    identity.propagation.itm_dsm.land_cover_blobs = false;
    let settings = LinkEvaluationSettings {
        propagation: identity.propagation.clone(),
        land_cover: identity.land_cover.clone(),
    };
    let engine = Engine::from_shared_managers(
        scratch.path(),
        terrain,
        cover,
        population,
        settings.propagation.clone(),
        settings.land_cover.clone(),
    );
    let mut direct = ScenarioRequest {
        desired_transmitter: node(1),
        receiver: node(2),
        frequency_mhz: 915.,
        ambient_noise: Default::default(),
        settings,
        scenario: CoChannelScenario {
            background_policy: SelectedFloorExcludesInterferers,
            interferers: vec![CoChannelInterferer {
                id: "3".into(),
                name: "Station 3".into(),
                transmitter: node(3),
                overlap_fraction: 0.5,
            }],
        },
    };
    let cancel = CancellationToken::new();
    let sinr_without_source = run(&engine, &direct, &cancel).unwrap().scenario.sinr_db;
    direct.scenario.interferers.push(CoChannelInterferer {
        id: "4".into(),
        name: "Station 4".into(),
        transmitter: node(4),
        overlap_fraction: 0.,
    });
    let expected = run(&engine, &direct, &cancel).unwrap().scenario;
    let mut draft = interference::Draft {
        reverse: false,
        frequency_mhz: 915.,
        policy: Some(SelectedFloorExcludesInterferers),
        sources: vec![(3, 0.5), (4, 0.)],
    };
    let build = |d: &interference::Draft| d.build(&identity, |id| Some(node(id))).unwrap();
    let launch = || {
        crate::app::link_profile_jobs::InterferenceJob::start(
            build(&draft),
            engine.terrain().clone(),
            engine.land_cover().clone(),
            engine.population().clone(),
        )
    };
    let job = launch();
    let started = std::time::Instant::now();
    let actual = loop {
        if let Some(report) = job.poll(engine.terrain(), engine.land_cover()) {
            break report.unwrap().scenario;
        }
        assert!(started.elapsed().as_secs() < 30);
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    let mut token = ProfileJobToken {
        identity: identity.clone(),
        generation: 1,
    };
    let mut study = interference::Study::default();
    study.sync(Some(&token));
    study.job = Some(launch());
    token.generation += 1;
    study.sync(Some(&token));
    assert!(
        study.job.is_none(),
        "The superseded worker must lose its reply channel"
    );
    // Queue the worker's reply before changing anything. A worker-side
    // revision check alone would miss both publications below.
    let queued = || {
        let pending = launch();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !pending.worker.is_finished() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        pending
    };
    let ctx = egui::Context::default();
    study.open = true;
    study.job = Some(queued());
    study.finish_frame(&ctx, engine.terrain(), engine.land_cover());
    let prior = study.result.as_deref().unwrap() as *const _;
    study.job = Some(queued());
    study.open = false;
    study.finish_frame(&ctx, engine.terrain(), engine.land_cover());
    assert!(study.job.is_none());
    assert!(
        std::ptr::eq(prior, study.result.as_deref().unwrap()),
        "Closing must preserve the previous result"
    );
    let pending = queued();
    engine
        .land_cover()
        .configure_worldcover(&[], &Default::default())
        .unwrap();
    assert!(
        matches!(pending.poll(engine.terrain(),engine.land_cover()), Some(Err(e)) if e.contains("WorldCover"))
    );
    let pending = queued();
    engine.terrain().update_config(engine.terrain().config());
    assert!(
        matches!(pending.poll(engine.terrain(),engine.land_cover()), Some(Err(e)) if e.contains("Terrain"))
    );
    let sinr_zero_overlap = actual.sinr_db;
    assert!(sinr_without_source.is_some());
    assert_eq!(sinr_without_source, sinr_zero_overlap);
    assert_eq!(actual.desired_signal_dbm, expected.desired_signal_dbm);
    assert_eq!(
        actual.selected_background_dbm,
        expected.selected_background_dbm
    );
    assert_eq!(
        actual.background_plus_interference_dbm,
        expected.background_plus_interference_dbm
    );
    assert_eq!(actual.sinr_db, expected.sinr_db);
    assert_eq!(actual.contributions.len(), 2);
    for (a, b) in actual.contributions.iter().zip(expected.contributions) {
        assert_eq!(a.received_power_dbm, b.received_power_dbm);
        assert_eq!(a.coupled_power_dbm, b.coupled_power_dbm);
    }
    let power = actual.contributions[0].received_power_dbm.unwrap();
    let floor = actual.selected_background_dbm;
    let total = 10. * (10f64.powf(floor / 10.) + 0.5 * 10f64.powf(power / 10.)).log10();
    assert!((actual.background_plus_interference_dbm.unwrap() - total).abs() < 1e-9);
    let signal = |tx, dbm, fraction| Signal {
        tx,
        arrival: Tick(0)..Tick(1),
        profile: RADIO,
        power: PowerEvidence::Known(dbm),
        coupling: Some(fraction),
    };
    let slice = EnergySlice {
        rejection_version: REJECTION_VERSION,
        rx: 2,
        interval: Tick(0)..Tick(1),
        receiver: RADIO,
        residual_dbm: Some(floor),
        signals: vec![
            signal(1, actual.desired_signal_dbm, 1.),
            signal(3, power, 0.5),
        ],
    };
    assert_eq!(slice.sinr_db(1), actual.sinr_db);
    draft.policy = Some(SelectedFloorIncludesInterferers);
    let inclusive = run(&engine, &build(&draft), &cancel).unwrap().scenario;
    assert_eq!(inclusive.background_plus_interference_dbm, Some(floor));
    assert_eq!(inclusive.sinr_db, Some(actual.legacy_snr_db));
    draft.reverse = true;
    let reverse = run(&engine, &build(&draft), &cancel).unwrap();
    assert_eq!(
        (reverse.desired_transmitter.id, reverse.receiver.id),
        (2, 1)
    );
    let mut one_way = build(&draft);
    one_way.ambient_noise.atmospheric =
        Some(crate::engine::atmospheric::AtmosphericNoiseSettings::prepared(1, 0));
    let rx = &mut one_way.receiver;
    rx.measured_noise_floors.push(
        serde_json::from_value(serde_json::json!({
            "center_frequency_hz":915000000.0,
            "noise_equivalent_bandwidth_hz":rx.noise_equivalent_bandwidth_hz,
            "equipment_configuration_id":rx.equipment_configuration_id,
            "value_dbm":-92.0
        }))
        .unwrap(),
    );
    let report = run(&engine, &one_way, &cancel).unwrap();
    assert!(report.legacy_link.is_none());
    let output = egui::Context::default().run_test_frame(Default::default(), |ui| {
        interference::show_report(ui, &report);
    });
    let lines = text_shapes(&output);
    assert!(
        lines
            .iter()
            .any(|s| s.contains("Two-way report unavailable"))
    );
    assert!(
        lines
            .iter()
            .any(|s| s.contains(&format!("SINR {:.2} dB", report.scenario.sinr_db.unwrap())))
    );
}

#[test]
fn desktop_interference_rejects_bad_inputs() {
    use crate::engine::interference::BackgroundPolicy;
    let identity = interference_identity();
    let mut draft = interference::Draft {
        frequency_mhz: 915.,
        ..Default::default()
    };
    let resolve = |id| {
        Some(
            crate::graph::models::NodeProfile {
                id,
                name: format!("Source {id}"),
                ..Default::default()
            }
            .resolve(None),
        )
    };
    assert!(draft.build(&identity, resolve).is_err());
    draft.policy = Some(BackgroundPolicy::ModeledWithoutOccupancy);
    draft.sources = vec![(3, 1.)];
    assert!(draft.build(&identity, |_| None).is_err());
    assert!(draft.build(&identity, resolve).is_ok());
    let mut marker = resolve(3).unwrap();
    marker.node_type = crate::graph::models::NodeType::Marker;
    assert!(
        draft.build(&identity, |_| Some(marker.clone())).is_err(),
        "A previously selected transmitter converted to a marker must be rejected"
    );
    for frequency in [0., f64::NAN, f64::INFINITY, 6001.] {
        draft.frequency_mhz = frequency;
        assert!(draft.build(&identity, resolve).is_err());
    }
    draft.frequency_mhz = 915.;
    for sources in [
        vec![(1, -0.1)],
        vec![(1, 1.1)],
        vec![(3, f64::NAN)],
        vec![(1, 1.), (1, 0.)],
        vec![(identity.source.id, 1.)],
        vec![(identity.target.id, 1.)],
    ] {
        draft.sources = sources;
        assert!(draft.build(&identity, resolve).is_err());
    }
    draft.sources = (1..=64).map(|id| (id, 1.)).collect();
    assert!(draft.build(&identity, resolve).is_ok());
    draft.sources.push((65, 1.));
    assert!(
        draft
            .build(&identity, |_| panic!("must reject before lookup"))
            .is_err()
    );
}

#[test]
fn desktop_interference_picker_distinguishes_markers_and_radios() {
    use crate::graph::models::{NodeProfile, NodeType};
    egui::Context::default().run_test_frame(Default::default(), |ui| {
        let mut node = NodeProfile {
            id: 3,
            name: "Hilltop".into(),
            ..Default::default()
        };
        assert!(interference::transmitter_button(ui, &node, false).enabled());
        assert!(!interference::transmitter_button(ui, &node, true).enabled());
        node.node_type = NodeType::Marker;
        assert!(!interference::transmitter_button(ui, &node, false).enabled());
    });
}

#[test]
fn desktop_interference_controls_reverse_at_high_dpi() {
    let ctx = egui::Context::default();
    ctx.set_pixels_per_point(2.);
    let mut mesh = crate::graph::routing::MeshNetwork::new();
    mesh.add_node(crate::graph::models::NodeProfile {
        id: 3,
        name: "Hilltop".into(),
        ..Default::default()
    });
    let identity = interference_identity();
    let mut draft = interference::Draft {
        frequency_mhz: 915.,
        ..Default::default()
    };
    let mut frame = |events| {
        ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800., 700.),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                assert!(!draft.controls(ui, &identity, &mesh));
            },
        )
    };
    frame(vec![]);
    let output = frame(vec![]);
    assert!(
        text_shapes(&output)
            .iter()
            .any(|s| s.contains("Choose a background"))
    );
    let point = output
        .shapes
        .iter()
        .find_map(|shape| match &shape.shape {
            egui::Shape::Text(t) if t.galley.text() == "B → A" => {
                Some(t.pos + t.galley.size() * 0.5)
            }
            _ => None,
        })
        .unwrap();
    for pressed in [true, false] {
        frame(vec![
            egui::Event::PointerMoved(point),
            egui::Event::PointerButton {
                pos: point,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
    }
    frame(vec![egui::Event::Key {
        key: egui::Key::Tab,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }]);
    assert!(ctx.memory(|m| m.focused().is_some()));
    assert!(draft.reverse);
}
