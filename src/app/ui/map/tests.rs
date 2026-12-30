use super::{
    HamSiteScoreLookup, LINK_SELECTED_WIDTH_SCALE, LINK_UNRELATED_ALPHA_SCALE,
    LinkSelectionEmphasis, MIN_CHILD_CENTERS_FOR_REFINED_PARENT, PREVIEW_LINK_DASH_PX,
    PREVIEW_LINK_GAP_PX, SITE_FINDER_EDGE_NEIGHBORS, SiteFinderVectorRenderInput,
    SiteFinderVectorViewKey, add_line_quad, build_site_finder_vector_overlay, fade_color,
    ham_operator_class_symbol, link_selection_emphasis, owns_site_finder_edge,
    paint_dashed_polyline, preview_link_pair, refined_parents, site_score_shade,
};

#[test]
fn the_best_site_score_is_the_green_end() {
    assert_eq!(site_score_shade(9.0, 1.0, 9.0), 1.0);
    assert_eq!(site_score_shade(1.0, 1.0, 9.0), 0.0);
    assert_eq!(site_score_shade(5.0, 5.0, 5.0), 0.5);
}
use crate::app::test_frame::RunTestFrame;
use crate::graph::models::{DirectedLink, NodeProfile, NodeType};
use crate::graph::routing::MeshNetwork;

#[test]
fn remembered_map_menu_blocks_hover_before_the_menu_is_drawn() {
    let ctx = egui::Context::default();
    let _ = ctx.run_test_frame(Default::default(), |ui| {
        let response = ui.allocate_response(egui::vec2(200.0, 150.0), egui::Sense::click());
        let menu = egui::Popup::context_menu(&response);
        egui::Popup::open_id(ui.ctx(), menu.get_id());
        assert!(response.context_menu_opened());
        assert!(super::map_popup_open(ui.ctx()));
        egui::Popup::close_id(ui.ctx(), menu.get_id());
        assert!(!super::map_popup_open(ui.ctx()));
    });
}

#[test]
fn waev_preview_paints_visible_station_and_culls_distant_station() {
    let ctx = egui::Context::default();
    let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
    let mut memory = walkers::MapMemory::default();
    memory.center_at(walkers::Position::new(-122.336, 47.366));
    let _ = memory.set_zoom(13.0);
    let stations = vec![
        crate::analysis::waev::MapStation {
            id: "AAAAAAAAAAAAAAAA".into(),
            role: "observer".into(),
            lat: 47.366,
            lon: -122.336,
        },
        crate::analysis::waev::MapStation {
            id: "BBBBBBBBBBBBBBBB".into(),
            role: "repeater".into(),
            lat: 48.0,
            lon: -122.0,
        },
    ];
    let mut orange = 0;
    for _ in 0..2 {
        let output = ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(rect),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    walkers::Map::new(None, &mut memory, walkers::Position::new(-122.336, 47.366))
                        .show(ui, |ui, response, projector, _| {
                            super::paint_waev_stations(
                                ui,
                                response.rect,
                                projector,
                                &stations,
                                None,
                                false,
                            );
                        });
                });
            },
        );
        orange = output.shapes.iter().filter(|shape| matches!(&shape.shape, egui::Shape::Circle(circle) if circle.fill == egui::Color32::from_rgb(255, 174, 32))).count();
    }
    assert_eq!(orange, 1);
}

fn snapshot_rows(count: usize, score: f32) -> std::sync::Arc<crate::site_results::SiteResults> {
    std::sync::Arc::new(
        vec![
            crate::app::SiteFinderResult {
                explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                    calculation: None,
                    target_points: None,
                    diversity: None,
                    evaluated_origin: None
                }),
                lat: 47.366,
                lon: -122.336,
                score,
                base_score: score,
                count_good: 0,
                count_fair: 0,
                count_marg: 0,
                count_none: 0,
                count_unavailable: 0,
                resolution_m: 100.0,
            };
            count
        ]
        .into(),
    )
}

#[test]
fn site_snapshot_completed_capture_reuses_result_storage() {
    let results = snapshot_rows(super::SITE_FINDER_RASTER_PREVIEW_MIN_HEXES + 1, 1.0);
    let overlays = snapshot_rows(1, 2.0);
    let mut slot = None;
    let snapshot =
        super::SiteFinderResultsSnapshot::get_or_create(&mut slot, 1, &results, &overlays);
    assert!(std::sync::Arc::ptr_eq(&snapshot.results, &results));
    assert!(std::sync::Arc::ptr_eq(&snapshot.overlays, &overlays));
    assert_eq!(std::sync::Arc::strong_count(&results), 2);
    assert_eq!(std::sync::Arc::strong_count(&overlays), 2);
}

#[test]
fn site_snapshot_equal_length_replacement_captures_current_rows() {
    let original = snapshot_rows(1, 1.0);
    let replacement = snapshot_rows(1, 9.0);
    let overlays = snapshot_rows(0, 0.0);
    let mut slot = None;
    super::SiteFinderResultsSnapshot::get_or_create(&mut slot, 1, &original, &overlays);
    let snapshot =
        super::SiteFinderResultsSnapshot::get_or_create(&mut slot, 1, &replacement, &overlays);
    assert_eq!(snapshot.results[0].score, 9.0);
    assert!(std::sync::Arc::ptr_eq(&snapshot.results, &replacement));
    assert_eq!(std::sync::Arc::strong_count(&original), 1);
}

#[test]
fn site_snapshot_small_vector_view_launches_shared_background_geometry() {
    let ctx = egui::Context::default();
    let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
    let mut memory = walkers::MapMemory::default();
    memory.center_at(walkers::Position::new(-122.336, 47.366));
    let _ = memory.set_zoom(13.0);
    let results = snapshot_rows(1, 1.0);
    let overlays = snapshot_rows(0, 0.0);
    let mut cache = None;
    let mut work = super::SiteFinderVectorWork::default();
    let mut frame = || {
        let mut first_rendered = None;
        let _ = ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(rect),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    walkers::Map::new(None, &mut memory, walkers::Position::new(-122.336, 47.366))
                        .show(ui, |ui, response, projector, memory| {
                            let rendered = super::paint_site_finder_vector_overlay(
                                ui.painter(),
                                super::SiteFinderVectorRenderInput {
                                    clip_rect: response.rect,
                                    projector,
                                    zoom: memory.zoom(),
                                    results: &results,
                                    overlays: &overlays,
                                    opacity: 0.7,
                                    blend_mode: crate::map::tiles::OverlayBlendMode::Normal,
                                    revision: 1,
                                    scan_version: 1,
                                },
                                &mut cache,
                                &mut work,
                            );
                            first_rendered.get_or_insert(rendered);
                        });
                });
            },
        );
        first_rendered.expect("the map ran its render callback")
    };
    assert!(!frame(), "even one row must build outside the UI frame");
    let started = std::time::Instant::now();
    while !frame() {
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(cache.is_some());
    let snapshot = work.snapshot.as_ref().expect("render input was captured");
    assert!(std::sync::Arc::ptr_eq(&snapshot.results, &results));
    assert!(std::sync::Arc::ptr_eq(&snapshot.overlays, &overlays));
}

#[test]
fn wheel_zoom_step_is_stable_across_frame_intervals() {
    fn sample(frame_dt: f64) -> Vec<f64> {
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let mut memory = walkers::MapMemory::default();
        memory.center_at(walkers::Position::new(-122.336, 47.366));
        let _ = memory.set_zoom(13.0);
        let mut zoom_deltas = Vec::new();
        for frame in 0..48 {
            let raw = egui::RawInput {
                screen_rect: Some(rect),
                time: Some(frame as f64 * frame_dt),
                predicted_dt: 1.0 / 60.0,
                events: if frame < 24 {
                    vec![egui::Event::PointerMoved(rect.center())]
                } else {
                    vec![
                        egui::Event::PointerMoved(rect.center()),
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: egui::vec2(0.0, 12.0),
                            phase: egui::TouchPhase::Move,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ]
                },
                ..Default::default()
            };
            let before = memory.zoom();
            let _ = ctx.run_test_frame(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    walkers::Map::new(None, &mut memory, walkers::Position::new(-122.336, 47.366))
                        .zoom_with_ctrl(false)
                        .zoom_speed(ui.input(super::map_zoom_speed))
                        .show(ui, |_, _, _, _| {});
                });
            });
            if frame >= 24 {
                zoom_deltas.push(memory.zoom() - before);
            }
        }
        zoom_deltas
    }
    let mut median_steps = Vec::new();
    for frame_dt in [1.0 / 60.0, 1.0 / 30.0, 1.0 / 15.0] {
        let deltas = sample(frame_dt);
        median_steps.push(deltas[12]);
        eprintln!(
            "wheel input interval={:.1}ms median_zoom_step={:.5} min={:.5} max={:.5}",
            frame_dt * 1000.0,
            deltas[12],
            deltas.iter().copied().fold(f64::INFINITY, f64::min),
            deltas.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        );
    }
    for step in median_steps.iter().skip(1) {
        assert!(
            (step - median_steps[0]).abs() < 0.01,
            "same wheel event zoomed by {step} instead of {}",
            median_steps[0]
        );
    }
    fn single_event_total(frame_dt: f64, normalized: bool) -> f64 {
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let mut memory = walkers::MapMemory::default();
        memory.center_at(walkers::Position::new(-122.336, 47.366));
        let _ = memory.set_zoom(13.0);
        for frame in 0..100 {
            let mut events = vec![egui::Event::PointerMoved(rect.center())];
            if frame == 24 {
                events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, 120.0),
                    phase: egui::TouchPhase::Move,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let raw = egui::RawInput {
                screen_rect: Some(rect),
                time: Some(frame as f64 * frame_dt),
                predicted_dt: 1.0 / 60.0,
                events,
                ..Default::default()
            };
            let _ = ctx.run_test_frame(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let speed = if normalized {
                        ui.input(super::map_zoom_speed)
                    } else {
                        2.0
                    };
                    walkers::Map::new(None, &mut memory, walkers::Position::new(-122.336, 47.366))
                        .zoom_with_ctrl(false)
                        .zoom_speed(speed)
                        .show(ui, |_, _, _, _| {});
                });
            });
        }
        memory.zoom() - 13.0
    }
    let mut normalized_totals = Vec::new();
    for normalized in [false, true] {
        for frame_dt in [1.0 / 60.0, 1.0 / 30.0, 1.0 / 15.0] {
            let total = single_event_total(frame_dt, normalized);
            eprintln!(
                "single wheel normalized={normalized} interval={:.1}ms total_zoom={:.5}",
                frame_dt * 1000.0,
                total
            );
            if normalized {
                normalized_totals.push(total);
            }
        }
    }
    for total in normalized_totals.iter().skip(1) {
        assert!(
            (total - normalized_totals[0]).abs() < 0.01,
            "one wheel event changed zoom by {total} instead of {}",
            normalized_totals[0]
        );
    }
}

#[test]
fn raster_worker_publishes_only_the_current_scan_and_zoom() {
    let ctx = egui::Context::default();
    let results = std::sync::Arc::new(crate::site_results::SiteResults::from(vec![
        crate::app::SiteFinderResult {
            explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                calculation: None,
                target_points: None,
                diversity: None,
                evaluated_origin: None,
            }),
            lat: 47.366,
            lon: -122.336,
            score: 1.0,
            base_score: 1.0,
            count_good: 0,
            count_fair: 0,
            count_marg: 0,
            count_none: 0,
            count_unavailable: 0,
            resolution_m: 100.0,
        },
    ]));
    let overlays = std::sync::Arc::new(crate::site_results::SiteResults::new());
    let mut work = super::SiteFinderRasterWork::default();
    let input = |zoom, revision| super::SiteFinderRasterInput {
        results: &results,
        overlays: &overlays,
        zoom,
        opacity: 0.7,
        revision,
        scan_version: revision,
        blend_mode: crate::map::tiles::OverlayBlendMode::Normal,
    };
    assert!(super::poll_site_finder_raster(&ctx, input(12.0, 1), &mut work).is_none());
    work.cancel();
    assert!(super::poll_site_finder_raster(&ctx, input(13.0, 2), &mut work).is_none());
    let started = std::time::Instant::now();
    let ready = loop {
        if let Some(ready) = super::poll_site_finder_raster(&ctx, input(13.0, 2), &mut work) {
            break ready;
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    assert_eq!(ready.key.revision, 2);
    assert_eq!(ready.key.zoom_bits, 13.0_f32.to_bits());
    assert!(ready.size[0] > 0 && ready.size[1] > 0);
}

fn selection(
    ids: &[crate::graph::models::NodeId],
) -> std::collections::HashSet<crate::graph::models::NodeId> {
    ids.iter().copied().collect()
}

/// A two-node mesh with no links, i.e. the state that earns a provisional
/// link.
fn unlinked_pair() -> MeshNetwork {
    let mut mesh = MeshNetwork::new();
    for id in [1, 2] {
        mesh.add_node(NodeProfile {
            id,
            name: id.to_string(),
            lat: 47.5,
            lon: -122.0,
            ..Default::default()
        });
    }
    mesh
}

#[test]
fn exactly_two_unlinked_nodes_earn_a_provisional_link() {
    let mesh = unlinked_pair();

    assert_eq!(
        preview_link_pair(&mesh, &selection(&[2, 1]), false),
        Some((1, 2)),
        "the pair should be ordered by id regardless of selection order"
    );

    // Any other selection size leaves nothing to preview, which is what
    // makes the link disappear.
    assert_eq!(preview_link_pair(&mesh, &selection(&[1]), false), None);
    assert_eq!(preview_link_pair(&mesh, &selection(&[]), false), None);

    // Endpoints move every frame during a drag, and each move would cost a
    // full ITM sweep.
    assert_eq!(preview_link_pair(&mesh, &selection(&[1, 2]), true), None);
}

#[test]
fn a_pair_with_a_real_link_never_gets_a_provisional_one() {
    let mut mesh = unlinked_pair();
    // Direction must not matter: a link either way means the calculation
    // already found the pair viable.
    mesh.add_link(DirectedLink {
        source_id: 2,
        target_id: 1,
        path_loss_db: 120.0,
        snr_db: 15.0,
        rsl_dbm: -90.0,
        receiver_noise: None,
        provenance: Default::default(),
    });

    assert_eq!(preview_link_pair(&mesh, &selection(&[1, 2]), false), None);
}

#[test]
fn unusable_nodes_are_not_given_a_provisional_link() {
    for mutate in [
        (|node: &mut NodeProfile| node.enabled = false) as fn(&mut NodeProfile),
        |node: &mut NodeProfile| node.hidden = true,
        |node: &mut NodeProfile| node.node_type = NodeType::Marker,
    ] {
        let mut mesh = unlinked_pair();
        let mut node = mesh.get_node(2).expect("node b exists").clone();
        mutate(&mut node);
        mesh.update_node(2, node);

        assert_eq!(
            preview_link_pair(&mesh, &selection(&[1, 2]), false),
            None,
            "a node that cannot carry a link should not be given a provisional one"
        );
    }

    // A pair that is missing entirely (stale selection) is also skipped.
    let mesh = MeshNetwork::new();
    assert_eq!(preview_link_pair(&mesh, &selection(&[1, 2]), false), None);
}

#[test]
fn dashed_polyline_alternates_lit_runs_and_terminates() {
    let painter = egui::Painter::new(
        egui::Context::default(),
        egui::LayerId::debug(),
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 1000.0)),
    );

    // One long horizontal run plus a zero-length segment, which the phase
    // walk must step over rather than spin on.
    let period = PREVIEW_LINK_DASH_PX + PREVIEW_LINK_GAP_PX;
    let length = period * 4.0;
    let points = [
        (egui::pos2(0.0, 0.0), egui::Color32::RED),
        (egui::pos2(length, 0.0), egui::Color32::GREEN),
        (egui::pos2(length, 0.0), egui::Color32::BLUE),
    ];

    paint_dashed_polyline(&painter, &points, 3.0);
    let shapes = painter.ctx().graphics_mut(|graphics| {
        graphics
            .get(painter.layer_id())
            .map_or(0, |list| list.next_idx().0)
    });

    // Four dash periods over the run, so four lit runs — proof the gaps are
    // actually left unpainted rather than the whole line being drawn.
    assert_eq!(shapes, 4);
}

#[test]
fn packet_route_link_paints_clipped_dashes_and_a_direction_whisker() {
    let ctx = egui::Context::default();
    let color = egui::Color32::LIGHT_BLUE;
    let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
        let bounds = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(180.0, 110.0));
        super::paint_dashed_route_link(
            &ui.painter().with_clip_rect(bounds),
            egui::pos2(-10_000.0, 50.0),
            egui::pos2(10_000.0, 50.0),
            color,
        );
    });
    let lines = output.shapes.iter().filter_map(|shape| match &shape.shape {
        egui::Shape::LineSegment { points, stroke } if stroke.color == color => Some(points),
        _ => None,
    });
    let (dashes, whiskers): (Vec<&[egui::Pos2; 2]>, Vec<&[egui::Pos2; 2]>) =
        lines.partition(|points| (points[0].y - points[1].y).abs() < 0.01);
    assert!(dashes.len() > 5 && dashes.len() < 20);
    assert!(dashes.windows(2).all(|pair| pair[0][1].x < pair[1][0].x));
    assert_eq!(whiskers.len(), 1);
    assert!(whiskers[0][0].x > whiskers[0][1].x);
}

#[test]
fn link_emphasis_bolds_selected_links_and_fades_the_rest() {
    let selection = std::collections::HashSet::from([1, 3]);

    // Nothing selected renders exactly as before.
    assert_eq!(
        link_selection_emphasis(&std::collections::HashSet::new(), 1, 2),
        LinkSelectionEmphasis::NEUTRAL
    );

    // Touching any selected node counts, from either end.
    for (src, dst) in [(1, 2), (2, 1), (2, 3), (1, 3)] {
        let emphasis = link_selection_emphasis(&selection, src, dst);
        assert_eq!(emphasis.width_scale, LINK_SELECTED_WIDTH_SCALE);
        assert_eq!(emphasis.alpha_scale, 1.0);
    }

    // Links clear of the selection stay their normal width but dim.
    let unrelated = link_selection_emphasis(&selection, 2, 4);
    assert_eq!(unrelated.width_scale, 1.0);
    assert_eq!(unrelated.alpha_scale, LINK_UNRELATED_ALPHA_SCALE);
}

#[test]
fn fading_a_link_color_is_multiplicative() {
    let translucent = egui::Color32::from_black_alpha(150);
    let faded = fade_color(translucent, LINK_UNRELATED_ALPHA_SCALE);

    // Already-transparent colors only ever get dimmer, never brighter.
    assert!(faded.a() < translucent.a());
    // A neutral (or greater) scale leaves the color untouched.
    assert_eq!(fade_color(translucent, 1.0), translucent);
}

#[test]
fn shared_vector_edge_has_one_owner() {
    let occupied = std::collections::HashSet::from([(0, 0), (1, 0)]);
    assert!(owns_site_finder_edge((0, 0), (1, 0), &occupied));
    assert!(!owns_site_finder_edge((1, 0), (0, 0), &occupied));
    assert!(owns_site_finder_edge((0, 0), (0, -1), &occupied));
}

#[test]
fn vector_edge_order_matches_axial_neighbors() {
    let resolution = 100.0;
    let lat_to_m = crate::engine::site_finder::GRID_LAT_M_PER_DEG;
    let lon_to_m = crate::engine::site_finder::GRID_LON_M_PER_DEG;
    let corners: [(f64, f64); 6] = std::array::from_fn(|index| {
        let angle = (30.0 + index as f64 * 60.0).to_radians();
        (resolution * angle.cos(), resolution * angle.sin())
    });

    for edge_index in 0..6 {
        let a = corners[edge_index];
        let b = corners[(edge_index + 1) % 6];
        // Move just beyond the edge midpoint into the neighboring hex.
        let x = (a.0 + b.0) * 0.5 * 1.01;
        let y = (a.1 + b.1) * 0.5 * 1.01;
        let actual = crate::engine::site_finder::latlon_to_hex_global(
            y / lat_to_m,
            x / lon_to_m,
            resolution,
        );
        assert_eq!(actual, SITE_FINDER_EDGE_NEIGHBORS[edge_index]);
    }
}

#[test]
fn vector_line_is_one_batched_antialiased_strip() {
    let mut mesh = egui::Mesh::default();
    add_line_quad(
        &mut mesh,
        egui::pos2(0.0, 0.0),
        egui::pos2(10.0, 0.0),
        1.0,
        egui::Color32::BLACK,
    );
    assert_eq!(mesh.vertices.len(), 8);
    assert_eq!(mesh.indices.len(), 18);
}

#[test]
fn subdivision_threshold_only_marks_the_actual_parent() {
    let parent_resolution = 90.0;
    for (q, r) in [(0, 0), (37, -12), (-5_000, 9_000)] {
        let (lat, lon) = crate::engine::site_finder::hex_to_latlon_global(q, r, parent_resolution);
        let children = crate::engine::site_finder::subdivide_hex(lat, lon, parent_resolution);
        let refined = refined_parents(children.into_iter(), parent_resolution);
        assert_eq!(refined, std::collections::HashSet::from([(q, r)]));
    }
}

#[test]
fn a_legacy_cluster_of_child_centers_still_marks_its_parent() {
    // Pre-alignment scans placed children off the lattice; four inside one parent suffice.
    let parent_resolution = 90.0;
    let (lat, lon) = crate::engine::site_finder::hex_to_latlon_global(3, 4, parent_resolution);
    let nudge = 1e-5;
    let children = (0..MIN_CHILD_CENTERS_FOR_REFINED_PARENT)
        .map(|i| (lat + nudge * i as f64 * 0.1, lon + nudge));
    assert!(refined_parents(children, parent_resolution).contains(&(3, 4)));
}

fn knockout_test_result(
    (lat, lon): (f64, f64),
    resolution_m: f64,
    score: f32,
) -> crate::app::SiteFinderResult {
    crate::app::SiteFinderResult {
        explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
            calculation: None,
            target_points: None,
            diversity: None,
            evaluated_origin: None,
        }),
        lat,
        lon,
        score,
        base_score: score,
        count_good: 0,
        count_fair: 0,
        count_marg: 0,
        count_none: 0,
        count_unavailable: 0,
        resolution_m,
    }
}

/// Painted fill area (px²) of each resolution tier, from the built triangles.
fn vector_fill_area_by_tier(
    results: Vec<crate::app::SiteFinderResult>,
    center: (f64, f64),
) -> Vec<f32> {
    let mut memory = walkers::MapMemory::default();
    let center = walkers::lat_lon(center.0, center.1);
    memory.center_at(center);
    memory.set_zoom(15.0).unwrap();
    let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1400.0, 1000.0));
    let projector = walkers::Projector::new(rect, &memory, center);
    let results = std::sync::Arc::new(crate::site_results::SiteResults::from(results));
    let overlays = std::sync::Arc::new(crate::site_results::SiteResults::new());
    let key = SiteFinderVectorViewKey {
        revision: 0,
        scan_version: 0,
        result_count: results.len(),
        center_lon_bits: 0,
        center_lat_bits: 0,
        zoom_bits: 0,
        clip_rect_bits: [0; 4],
        opacity_bits: 0,
        multiply: false,
    };
    let cache = build_site_finder_vector_overlay(
        SiteFinderVectorRenderInput {
            clip_rect: rect,
            projector: &projector,
            zoom: 15.0,
            results: &results,
            overlays: &overlays,
            opacity: 0.5,
            blend_mode: crate::map::tiles::OverlayBlendMode::default(),
            revision: 0,
            scan_version: 0,
        },
        key,
        None,
    )
    .expect("overlay builds");
    assert!(!cache.raster_lod);
    cache
        .tiers
        .iter()
        .map(|tier| {
            tier.fill
                .indices
                .as_chunks::<3>()
                .0
                .iter()
                .map(|triangle| {
                    let vertex = |i: u32| tier.fill.vertices[i as usize].pos;
                    let (a, b, c) = (
                        vertex(triangle[0]),
                        vertex(triangle[1]),
                        vertex(triangle[2]),
                    );
                    ((b.x - a.x) * (c.y - a.y) - (c.x - a.x) * (b.y - a.y)).abs() * 0.5
                })
                .sum()
        })
        .collect()
}

#[test]
fn refined_parent_is_knocked_out_instead_of_drawn_under_its_children() {
    use crate::engine::site_finder::{hex_to_latlon_global, subdivide_hex};
    let parent_resolution = 400.0;
    let parent = hex_to_latlon_global(0, 0, parent_resolution);
    let neighbor = hex_to_latlon_global(1, 0, parent_resolution);
    let children = subdivide_hex(parent.0, parent.1, parent_resolution);

    let parents_only = vec![
        knockout_test_result(parent, parent_resolution, 1.0),
        knockout_test_result(neighbor, parent_resolution, 2.0),
    ];
    let mut with_children = parents_only.clone();
    with_children.extend(
        children
            .into_iter()
            .map(|child| knockout_test_result(child, parent_resolution * 0.5, 3.0)),
    );

    let before = vector_fill_area_by_tier(parents_only, parent);
    let after = vector_fill_area_by_tier(with_children, parent);
    let hex_area = before[0] / 2.0;

    // The refined parent vanishes and the neighbor only loses what the protruding children
    // cover, so the coarse tier shrinks by roughly one hex plus a sliver.
    assert!(after[0] < hex_area * 1.0, "coarse area {}", after[0]);
    assert!(after[0] > hex_area * 0.5, "coarse area {}", after[0]);
    // Children are painted whole; nothing of them is knocked out.
    assert!(after[1] > hex_area * 0.9, "child area {}", after[1]);
}

#[test]
fn ham_score_lookup_prefers_the_finest_loaded_site_finder_tier() {
    let result = |resolution_m, score| crate::app::SiteFinderResult {
        explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
            calculation: None,
            target_points: None,
            diversity: None,
            evaluated_origin: None,
        }),
        lat: 47.61,
        lon: -122.33,
        score,
        base_score: score,
        count_good: 0,
        count_fair: 0,
        count_marg: 0,
        count_none: 0,
        count_unavailable: 0,
        resolution_m,
    };
    let lookup =
        HamSiteScoreLookup::new(&[result(500.0, 2.0)], &[result(100.0, 9.0)]).expect("lookup");

    assert_eq!(lookup.score(47.61, -122.33), Some(9.0));
}

#[test]
fn ham_marker_class_symbol_is_compact_and_explicit() {
    assert_eq!(ham_operator_class_symbol("t"), "T");
    assert_eq!(ham_operator_class_symbol(" G "), "G");
    assert_eq!(ham_operator_class_symbol(""), "?");
}

#[test]
fn ham_score_lookup_finds_nearby_points_inside_a_loaded_cell() {
    let result = crate::app::SiteFinderResult {
        explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
            calculation: None,
            target_points: None,
            diversity: None,
            evaluated_origin: None,
        }),
        lat: 47.61,
        lon: -122.33,
        score: 7.0,
        base_score: 7.0,
        count_good: 0,
        count_fair: 0,
        count_marg: 0,
        count_none: 0,
        count_unavailable: 0,
        resolution_m: 500.0,
    };
    let lookup = HamSiteScoreLookup::new(&[result], &[]).expect("lookup");
    let point_32_m_north = 47.61 + 32.0 / 111_320.0;

    assert_eq!(lookup.score(point_32_m_north, -122.33), Some(7.0));
    assert_eq!(lookup.score(47.61 + 700.0 / 111_320.0, -122.33), None);
}

#[test]
fn ham_score_lookup_uses_local_longitude_scale_at_high_latitudes() {
    let result = |lat, lon, score| crate::app::SiteFinderResult {
        explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
            calculation: None,
            target_points: None,
            diversity: None,
            evaluated_origin: None,
        }),
        lat,
        lon,
        score,
        base_score: score,
        count_good: 0,
        count_fair: 0,
        count_marg: 0,
        count_none: 0,
        count_unavailable: 0,
        resolution_m: 500.0,
    };
    // Including a distant low-latitude result must not distort the spatial
    // index used for an Alaska result in the same resolution tier.
    let lookup = HamSiteScoreLookup::new(&[result(0.0, 0.0, 1.0), result(71.0, -156.0, 8.0)], &[])
        .expect("lookup");
    let point_520_m_east = -156.0 + 520.0 / (111_320.0 * 71.0_f64.to_radians().cos());

    assert_eq!(lookup.score(71.0, point_520_m_east), Some(8.0));
}

#[test]
fn context_menu_target_precedence_prefers_node_then_link_then_site_finder() {
    assert_eq!(
        super::resolve_context_menu_target_precedence(Some(1), Some((1, 2)), true, false),
        (None, false, false)
    );
    assert_eq!(
        super::resolve_context_menu_target_precedence(None, Some((1, 2)), true, false),
        (Some((1, 2)), true, false)
    );
    assert_eq!(
        super::resolve_context_menu_target_precedence(None, Some((1, 2)), false, true),
        (None, false, true)
    );
    assert_eq!(
        super::resolve_context_menu_target_precedence(None, None, false, false),
        (None, false, true)
    );
}

#[test]
fn map_node_context_menu_layout_has_single_packet_delivery_and_clear_order() {
    use crate::app::InterfaceLevel;
    use crate::app::test_frame::RunTestFrame;
    use crate::app::ui::windows;
    let mut mesh = MeshNetwork::new();
    mesh.add_node(NodeProfile {
        id: 1,
        name: "Capitol Peak".into(),
        lat: 47.0,
        lon: -123.0,
        ..Default::default()
    });
    let access = windows::NodeMenuAccess {
        edit_nodes: true,
        edit_catalog: true,
    };
    let ctx = egui::Context::default();
    let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
        crate::app::ui::interface_level::with_level(InterfaceLevel::Experimental, || {
            super::node_menu::Menu {
                mesh: &mesh,
                selected: &std::collections::HashSet::from([1]),
                access,
                neighbor: None,
                pinned: false,
                route_blocker: None,
                path_start: None,
            }
            .show(ui, 1, &mut None, |_, lat, lon| {
                assert_eq!((lat, lon), (47.0, -123.0))
            });
        });
    });
    let mut items: Vec<(f32, String)> = output
        .shapes
        .iter()
        .filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) => Some((text.pos.y, text.galley.text().to_owned())),
            _ => None,
        })
        .collect();
    items.sort_by(|a, b| a.0.total_cmp(&b.0));

    let packet_count = items
        .iter()
        .filter(|(_, text)| text == "Packet Delivery")
        .count();
    assert_eq!(
        packet_count, 1,
        "Packet Delivery must appear once: {items:?}"
    );
    assert!(!items.iter().any(|(_, text)| text == "Add Node Here"));

    let y_of = |label: &str| {
        items
            .iter()
            .find(|(_, text)| text == label)
            .map(|(y, _)| *y)
            .unwrap_or_else(|| panic!("missing {label:?} in {items:?}"))
    };
    assert!(y_of("Capitol Peak") < y_of("Edit…"));
    assert!(y_of("Edit…") < y_of("Show Neighbors"));
    assert!(y_of("Show Neighbors") < y_of("Packet Delivery"));
    assert!(y_of("Packet Delivery") < y_of("Simulate Traffic from Here…"));
    assert!(y_of("Packet Delivery") < y_of("Open in Google Maps"));
    assert!(y_of("Open in Google Maps") < y_of("Delete"));
}
