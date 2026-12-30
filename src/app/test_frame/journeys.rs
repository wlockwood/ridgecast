//! Run the real app in a child test process. egui, the terrain main-thread
//! marker, download gates, and user preferences all have process-wide state.
//! Only native window creation and display submission are omitted.
use super::RunTestFrame;
use crate::app::{RidgeCastApp, network_document::DocumentTransition};
use eframe::{
    App,
    egui::{self, Event, Modifiers, Pos2, Rect, Vec2},
};
use ridgecast_engine::starter::Scenario;
use std::time::{Duration, Instant};

#[test]
fn offline_desktop_journeys() {
    const CHILD: &str = "RIDGECAST_FRAME_CHILD";
    if std::env::var_os(CHILD).is_none() {
        for width in [1024, 1920] {
            let dir = tempfile::tempdir().unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .current_dir(dir.path())
                .env(CHILD, width.to_string())
                .env("RIDGECAST_FRAME_ROOT", dir.path())
                .args([
                    "--exact",
                    "app::test_frame::journeys::offline_desktop_journeys",
                    "--nocapture",
                ])
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&out.stderr);
            eprintln!("{log}");
            assert!(
                out.status.success() && log.contains("Journeys passed"),
                "{}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
        return;
    }
    let root = std::env::current_dir().unwrap();
    assert_eq!(
        root,
        std::path::PathBuf::from(std::env::var_os("RIDGECAST_FRAME_ROOT").unwrap())
    );
    assert!(root.starts_with(std::env::temp_dir()));
    crate::shared_config::TEST_STORAGE
        .set(root.join("cache"))
        .unwrap();
    let settings = crate::engine::terrain::TerrainManagerConfig {
        downloads_offline: true,
        ..Default::default()
    };
    std::fs::write(
        "terrain_config.json",
        serde_json::to_vec(&settings).unwrap(),
    )
    .unwrap();
    let ctx = egui::Context::default();
    ctx.all_styles_mut(|s| {
        s.animation_time = 0.;
        s.interaction.tooltip_delay = 0.;
        s.interaction.tooltip_grace_time = 0.;
    });
    let size = if std::env::var(CHILD).unwrap() == "1024" {
        egui::vec2(1024., 768.)
    } else {
        egui::vec2(1920., 1080.)
    };
    let mut app = RidgeCastApp::prepare_test_desktop(&ctx);
    app.guides.map_guide_auto_show = false;
    app.guides.node_guide_auto_show = false;

    app.guides.site_finder_guide_auto_show = false;
    let mut user = User {
        app,
        ctx,
        size,
        labels: vec![],
        times: vec![],
        frame: eframe::Frame::_new_kittest(),
        steps: 0,
    };
    user.run();
    user.times.sort_by(f64::total_cmp);
    let t = &user.times;
    eprintln!(
        "Journeys passed {} width {} frames {} p50 {:.2} p95 {:.2} max {:.2} ms",
        user.steps,
        size.x,
        t.len(),
        t[t.len() / 2],
        t[t.len() * 95 / 100],
        t.last().unwrap()
    );
}

struct User {
    app: Box<RidgeCastApp>,
    ctx: egui::Context,
    frame: eframe::Frame,
    size: Vec2,
    labels: Vec<(String, Rect)>,
    times: Vec<f64>,
    steps: usize,
}

impl User {
    fn frame(&mut self, events: Vec<Event>) {
        let start = Instant::now();
        let viewport = Rect::from_min_size(Pos2::ZERO, self.size);
        let modifiers = events
            .iter()
            .find_map(|e| match e {
                Event::PointerButton { modifiers, .. } | Event::Key { modifiers, .. } => {
                    Some(*modifiers)
                }
                _ => None,
            })
            .unwrap_or_default();
        let events = std::iter::once(Event::ModifiersChanged(modifiers))
            .chain(events)
            .collect();
        let input = egui::RawInput {
            screen_rect: Some(viewport),
            time: Some(self.times.len() as f64 / 30.),
            events,
            ..Default::default()
        };
        let out = self.ctx.run_test_frame(input, |ui| {
            self.app.logic(ui.ctx(), &mut self.frame);
            self.app.ui(ui, &mut self.frame);
        });
        self.labels.clear();
        for clipped in out.shapes {
            if let egui::Shape::Text(text) = clipped.shape {
                let rect = text
                    .visual_bounding_rect()
                    .intersect(clipped.clip_rect)
                    .intersect(viewport);
                if rect.is_positive() {
                    self.labels.push((text.galley.text().into(), rect));
                }
            }
        }
        let ms = start.elapsed().as_secs_f64() * 1000.;
        self.times.push(ms);
        // Catch stalls, allowing debug builds and concurrent CI compilation.
        assert!(ms < 2000., "Frame stalled {ms} ms");
        assert!(
            self.app.error_dialog.is_none(),
            "Error {:?}",
            self.app.error_dialog
        );
    }
    fn settle(&mut self) {
        for _ in 0..3 {
            self.frame(vec![]);
        }
    }
    fn wait(&mut self, reason: &str, until: impl Fn(&Self) -> bool) {
        let start = Instant::now();
        loop {
            self.frame(vec![]);
            if until(self) {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(9),
                "Timed out {reason}: {:?}",
                self.texts()
            );
            std::thread::sleep(Duration::from_millis(12));
        }
    }
    fn texts(&self) -> Vec<&str> {
        self.labels
            .iter()
            .map(|l| l.0.as_str())
            .rev()
            .take(80)
            .collect()
    }
    fn has(&self, text: &str) -> bool {
        self.labels.iter().any(|l| l.0.contains(text))
    }
    fn point(&self, text: &str) -> Pos2 {
        self.labels
            .iter()
            .rev()
            .find(|l| l.0 == text)
            .unwrap_or_else(|| panic!("Missing {text} in {:?}", self.texts()))
            .1
            .center()
    }
    fn click(&mut self, text: &str) {
        self.click_with_modifiers(text, Modifiers::NONE);
    }
    fn click_with_modifiers(&mut self, text: &str, modifiers: Modifiers) {
        self.settle();
        let pos = self.point(text);
        self.frame(vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            self.frame(vec![Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers,
            }]);
        }
        self.settle();
    }
    fn help(&mut self, label: &str, snippet: &str) {
        self.settle();
        let pos = self.point(label);
        for _ in 0..10 {
            self.frame(vec![Event::PointerMoved(pos)]);
            if self.has(snippet) {
                return;
            }
        }
        panic!("Missing tooltip for {label}: {:?}", self.texts())
    }
    fn step(&mut self, name: &str) {
        self.steps += 1;
        eprintln!("Journey {} {name}", self.steps);
    }
    fn open(&mut self, scenario: Scenario) {
        self.step(scenario.label());
        self.click("File");
        self.click("Starter Scenarios");
        self.click(scenario.label());
        // The Urban RF edit dirties the document. Its close check runs on a
        // worker and can outlast the menu click's settling frames.
        if scenario == Scenario::Coastal {
            self.wait("Urban close check", |u| {
                u.app.show_new_network_confirm
                    || u.app
                        .starter
                        .as_ref()
                        .is_some_and(|s| s.scenario == scenario)
            });
            self.discard_if_prompted();
        }
        self.wait("open starter", |u| {
            u.app
                .starter
                .as_ref()
                .is_some_and(|a| a.scenario == scenario)
                && !u.app.link_run.is_calculating
                && !u.app.coverage_run.is_calculating_coverage
        });
        assert_eq!(self.app.mesh.nodes().count(), 9);
        assert!(self.app.current_network_path.is_none());
        assert!(self.app.terrain_manager.config().downloads_offline);
        assert!(self.app.selection.selected_nodes.contains(&1));
        assert!(self.app.mesh.get_node(1).unwrap().radio.locked);
    }
    fn discard_if_prompted(&mut self) {
        if self.app.show_new_network_confirm {
            self.wait("enabled discard button", |u| {
                u.has("Discard Changes") && !u.has("Please wait…")
            });
            self.click("Discard Changes");
        }
    }
    fn run(&mut self) {
        self.step("First launch and unit choice");
        self.help("Metric", "distance and height");
        self.click("Metric");
        assert!(!self.app.show_first_launch_units);
        self.wait("startup", |u| !u.app.network_document.loading);
        self.county_outline_without_site_finder();
        self.find_peak();
        self.open(Scenario::Mountain);
        self.open(Scenario::Urban);
        self.offline_link_refresh();
        self.open(Scenario::Coastal);
        self.offline_readiness();
        self.explore();
        self.edit();
        self.diagnostics();
        self.imports();
        self.app
            .request_document_transition(&self.ctx, DocumentTransition::New);
        self.wait("new or guard", |u| {
            u.app.starter.is_none() || u.app.show_new_network_confirm
        });
        self.discard_if_prompted();
        self.wait("restore cache", |u| u.app.starter.is_none());
        assert!(self.app.amateur.show_overlay);
        self.step("Toggle Work Offline");
        self.app.set_work_offline(false);
        assert!(!self.app.terrain_manager.config().downloads_offline);
        self.app.set_work_offline(true);
        self.wait("idle", |u| {
            !u.app.link_run.is_calculating
                && !u.app.coverage_run.is_calculating_coverage
                && !u.app.network_document.loading
        });
        assert!(!self.app.show_new_network_confirm && self.steps >= 40);
        assert!(self.app.terrain_manager.config().downloads_offline);
    }
}

impl User {
    fn county_outline_without_site_finder(&mut self) {
        self.step("Draw a county outline without Site Finder results");
        assert!(!self.app.site_finder_has_results());
        let original = self.app.map_manager.memory.clone();
        let (west, east, south, north) = (-122.6, -121.4, 47.1, 47.8);
        self.app.amateur.highlighted_county =
            Some(std::sync::Arc::new(crate::amateur::CountyMatch {
                geoid: "00000".into(),
                name: "Sample County".into(),
                state_code: "WA".into(),
                state_name: "Washington".into(),
                lat: (south + north) / 2.0,
                lon: (west + east) / 2.0,
                min_lon: west,
                max_lon: east,
                min_lat: south,
                max_lat: north,
                rings: vec![vec![
                    (south, west),
                    (south, east),
                    (north, east),
                    (north, west),
                ]],
            }));
        self.app.fit_bounds(west, east, south, north);
        self.settle();
        assert!(
            self.has("Sample County, WA"),
            "the county outline should be painted without Site Finder results"
        );
        self.app.amateur.highlighted_county = None;
        self.app.map_manager.memory = original;
    }

    fn find_peak(&mut self) {
        self.step("Find a mountain peak with Control+F and Edit");
        let original = self.app.map_manager.memory.clone();
        self.app
            .map_manager
            .memory
            .center_at(walkers::Position::new(-122.30, 45.72));

        self.key(egui::Key::F, Modifiers::COMMAND);
        self.click("Peaks");
        self.frame(vec![Event::Text("Mt. Larc".into())]);
        self.wait("peak matches", |u| u.has("Clark, Washington"));
        self.key(egui::Key::Enter, Modifiers::NONE);
        let center = self.app.map_manager.memory.detached().unwrap();
        assert!((center.y() - 45.7168).abs() < 0.001);
        assert!((center.x() + 122.2960).abs() < 0.001);
        assert_eq!(self.app.map_manager.memory.zoom(), 13.0);

        self.click("Edit");
        self.click("Find Mountain Peaks…");
        self.wait("peak draft restored", |u| u.has("Mt. Larc"));
        // Enter must work even when ranking hasn't finished. Force a fresh
        // lookup and require a new marker, not just a temporary loading state.
        self.app.peak_search.clear();
        self.app.amateur.highlighted_find_point = None;
        self.key(egui::Key::Enter, Modifiers::NONE);
        self.wait("peak result shown on map", |u| {
            u.app.amateur.highlighted_find_point.is_some() && !u.has("nearest to")
        });

        // Verify single-field address input and Clear + Escape close.
        self.app.amateur.find_input = "Main Street".into();
        self.app.amateur.find_scope = crate::app::amateur_ui::FindScope::Address;
        self.key(egui::Key::F, Modifiers::COMMAND);
        self.frame(vec![Event::Text("Pine Street".into())]);
        assert_eq!(self.app.amateur.find_input, "Pine Street");
        self.click("Clear");
        assert!(self.app.amateur.find_input.is_empty());
        self.key(egui::Key::Escape, Modifiers::NONE);
        self.wait("Find closed", |u| {
            !u.has("Single-line search. Online street queries use the U.S. Census geocoder.")
        });
        self.app.map_manager.memory = original;
    }

    fn offline_link_refresh(&mut self) {
        use crate::{app::PreviewLinkEval, graph::models::DirectedLink, jobs::CalcMessage};
        self.step("Wait for offline inputs after a population refresh");
        self.app.selection.selected_nodes.insert(2);
        self.app.task_readiness.open = true;
        self.click("Selected-node coverage");
        self.click("Selected link/pairs");
        self.click("Population grading");
        self.click("Check task from disk");
        self.wait("link check", |u| u.has("locations ready"));
        assert!(!self.app.link_run.ambient_noise_results.is_empty());
        self.app.ambient_noise_population_data_revision =
            self.app.population_manager.data_revision().wrapping_add(1);
        self.wait("population refresh recheck", |u| {
            u.has("Run with available data")
        });
        self.settle();
        assert!(
            self.has("Run with available data"),
            "refresh replaced the incomplete check"
        );
        assert!(self.app.link_run.links_superseded);
        self.resume_links_during_benchmark();
        self.wait("accepted offline link refresh", |u| {
            !u.app.link_run.is_calculating && !u.app.link_run.ambient_noise_results.is_empty()
        });
        assert!(!self.app.link_run.links_superseded);
        self.app.ambient_noise_population_data_revision =
            self.app.population_manager.data_revision().wrapping_add(1);
        self.wait("second population refresh", |u| {
            u.has("Run with available data")
        });
        self.app.task_readiness.cancel_pending();
        self.app.task_readiness.open = false;
        self.settle();
        assert!(
            !self.app.task_readiness.open,
            "automatic refresh reopened a canceled task"
        );

        self.step("Retire old solver messages before a checked RF edit");
        let stale = DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 100.,
            snr_db: 20.,
            rsl_dbm: -80.,
            receiver_noise: None,
            provenance: Default::default(),
        };
        self.app.mesh.add_link(stale.clone());
        self.app.mesh.links_inputs = Some("old input identity".into());
        self.app.link_inspection.preview_link_eval = Some(PreviewLinkEval {
            source_id: 1,
            target_id: 2,
            endpoints: [(0., 0.); 2],
            points: Vec::new(),
        });
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(CalcMessage::PartialResult(vec![stale])).unwrap();
        tx.send(CalcMessage::LinkInputs("late identity".into()))
            .unwrap();
        tx.send(CalcMessage::Finished).unwrap();
        self.app.link_run.rx = Some(rx);
        self.app.link_run.is_calculating = true;
        let prior = self.app.mesh.get_node(1).unwrap().clone();
        let mut edited = prior.clone();
        edited.tx_power_dbm = Some(17.);
        self.app.mesh.update_node(1, edited);
        self.app.trigger_recalculation(&self.ctx, Some(1));
        assert!(self.app.task_readiness.open);
        assert!(self.app.link_run.rx.is_none() && !self.app.link_run.is_calculating);
        assert!(self.app.link_inspection.preview_link_eval.is_none());
        assert!(self.app.mesh.directed_link(1, 2).is_none());
        assert!(self.app.mesh.links_inputs.is_none());
        assert!(self.app.mesh.network_link_cache.is_none());
        assert!(self.app.link_run.links_superseded);
        self.app.task_readiness.cancel_pending();
        self.app.task_readiness.open = false;
        self.settle();
        assert!(self.app.mesh.directed_link(1, 2).is_none());
        assert!(self.app.mesh.links_inputs.is_none());
        self.app.mesh.update_node(1, prior);
        self.app.task_readiness = Default::default();
    }

    fn resume_links_during_benchmark(&mut self) {
        self.step("Cancel a benchmark started while waiting for offline links");
        assert!(!self.app.link_run.is_calculating);
        let (benchmark, complete) =
            crate::performance::PerformanceService::pending_benchmark_for_ui_tests();
        let original = std::mem::replace(&mut self.app.performance, benchmark);
        assert!(self.app.performance.is_running());
        self.click("Run with available data");
        complete();
        assert!(
            !self.app.performance.poll(),
            "contended calibration was published"
        );
        assert!(!self.app.performance.is_running());
        assert_eq!(self.app.performance.snapshot_revision(), 0);
        self.app.performance = original;
    }

    fn offline_readiness(&mut self) {
        self.step("Verify the selected coverage task offline");
        let original_scale = self.ctx.pixels_per_point();
        if self.size.x >= 1920. {
            self.ctx.set_pixels_per_point(2.);
        }
        self.app.task_readiness.open = true;
        self.help(
            "Prepare selected requirements online",
            "Turn off Work Offline",
        );
        self.help("Check task from disk", "Nothing is downloaded");
        self.click("Population grading");
        self.key(egui::Key::Tab, Modifiers::NONE);
        self.click("Check task from disk");
        self.wait("disk check", |u| u.has("locations ready"));
        assert!(self.has("Population") && self.has("Terrain elevation"));
        self.app.task_readiness.open = false;
        let version = self.app.coverage_run.active_coverage_version;
        self.app.trigger_coverage_for_selection(&self.ctx, false);
        assert!(self.app.task_readiness.open);
        self.wait("automatic disk recheck", |u| {
            u.has("Run with available data")
        });
        self.help("Run with available data", "missing inputs");
        assert_eq!(self.app.coverage_run.active_coverage_version, version);
        self.key(egui::Key::Tab, Modifiers::NONE);
        self.click("Run with available data");
        assert!(!self.has("Run with available data"));
        assert_ne!(self.app.coverage_run.active_coverage_version, version);
        self.wait("partial coverage", |u| {
            !u.app.coverage_run.is_calculating_coverage
        });
        self.step("Supersede the selected check with an all-sites run");
        self.app.trigger_coverage_for_selection(&self.ctx, false);
        self.app.trigger_coverage_for_all(&self.ctx);
        let all_sites = self.app.coverage_run.active_coverage_version;
        self.wait("all-sites coverage", |u| {
            !u.app.coverage_run.is_calculating_coverage && !u.has("Cancel task work")
        });
        assert!(!self.has("Run with available data"));
        assert_eq!(self.app.coverage_run.active_coverage_version, all_sites);
        assert!(self.app.coverage_settings.all_sites);
        self.app.task_readiness.open = false;
        self.ctx.set_pixels_per_point(original_scale);
        self.settle();
    }

    fn explore(&mut self) {
        if !self.has("Hex radius") {
            self.click("Coverage");
        }
        for meters in [200., 50., 15.] {
            self.step(&format!("Enter a {meters} m cell radius"));
            self.click("80");
            self.frame(vec![Event::Text(meters.to_string())]);
            self.key(egui::Key::Enter, Modifiers::NONE);
            assert_eq!(self.app.coverage_settings.hex_resolution_m, meters);
            self.wait("coverage", |u| !u.app.coverage_run.is_calculating_coverage);
            self.app.undo(&self.ctx);
            self.settle();
            assert_eq!(self.app.coverage_settings.hex_resolution_m, 80.);
            assert_eq!(self.app.mesh.config.coverage_hex_resolution_m, 80.);
        }
        self.step("Experimental mode");
        self.app
            .set_interface_mode(crate::config::InterfaceMode::Experimental, &self.ctx);
        self.settle();
        assert!(self.has("Analysis"));
        self.paths();
        self.style();
        self.step("Viewshed and panorama");
        self.app.viewshed.open_at(crate::engine::terrain::GeoPoint {
            lat: 43.5,
            lon: -78.5,
        });
        self.click("Calculate viewshed");
        self.wait("viewshed", |u| u.has("ground at observer"));
        self.app.viewshed = Default::default();
        self.scans();
        self.step("Channel planning");
        self.click("Analysis");
        self.click("Channel & Tone Planner…");
        self.help("Apply Plan", "Preview a changed");
        self.app.channel_planner.test_pool();
        self.click("Preview");
        self.wait("channel plan", |u| u.has("Weighted cost"));
        let before = self.app.mesh.get_node(1).unwrap().radio;
        let radios = |u: &User| u.app.mesh.nodes().map(|n| n.radio).collect::<Vec<_>>();
        let original = radios(self);
        self.click("Apply Plan");
        assert_ne!(original, radios(self));
        assert_eq!(before, self.app.mesh.get_node(1).unwrap().radio);
        self.app.channel_planner = Default::default();
        self.app.undo(&self.ctx);
        assert_eq!(original, radios(self));
        self.wait("undo channel plan", |u| !u.app.link_run.is_calculating);
        self.step("Portfolio");
        self.click("Analysis");
        self.click("Optimize Network Sites…");
        self.app.portfolios.set_radius();
        self.click("Use markers");
        self.help("Apply Portfolio", "Select a verified");
        self.click("Optimize");
        self.wait("optimization", |u| u.has("Candidate constraints"));
        let id = self.app.portfolios.matrix_id().unwrap().0;
        for (action, pinned, banned) in [("Pin", 1, 0), ("Ban", 0, 1)] {
            self.step(action);
            self.click(action);
            self.wait("cached optimization", |u| {
                u.app.portfolios.matrix_id().is_some()
            });
            assert_eq!(self.app.portfolios.matrix_id(), Some((id, pinned, banned)));
        }
        self.step("Apply and undo portfolio");
        self.click("Apply Portfolio");
        assert!(self.app.mesh.nodes().count() > 9);
        self.app.portfolios = Default::default();
        self.app.undo(&self.ctx);
        assert_eq!(self.app.mesh.nodes().count(), 9);
    }
}

impl User {
    fn style(&mut self) {
        use crate::display::OverlayBlendMode;
        self.step("Recolor and draw symbols");
        self.app.radio_settings.show_fade_margin_window = true;
        let smooth = self.app.mesh.config.smooth_coverage_colors;
        self.click("Smooth coverage colors");
        assert_ne!(self.app.mesh.config.smooth_coverage_colors, smooth);
        self.app.radio_settings.show_fade_margin_window = false;
        // Color bands are baked into the output cells during merge. Wait
        // for that publication before checking the display-only edits.
        self.wait("recolor", |u| !u.app.coverage_run.is_calculating_coverage);
        let version = self.app.coverage_run.active_coverage_version;
        self.app.layers.show_layers_drawer = true;
        let symbols = self.app.coverage_settings.use_patterns;
        self.click("Use Patterns (Colorblind)");
        assert_ne!(self.app.coverage_settings.use_patterns, symbols);
        self.step("Opacity and blend");
        let opacity = self.app.coverage_settings.opacity;
        let mode = self.app.coverage_settings.blend_mode;
        let other = if mode == OverlayBlendMode::Multiply {
            OverlayBlendMode::Normal
        } else {
            OverlayBlendMode::Multiply
        };
        self.click(mode.label());
        self.click(other.label());
        assert_eq!(self.app.coverage_settings.blend_mode, other);
        self.app.begin_coverage_edit();
        self.app.coverage_settings.opacity = 0.42;
        self.settle();
        self.app.undo(&self.ctx);
        self.settle();
        assert_eq!(self.app.coverage_settings.opacity, opacity);
        assert_eq!(self.app.coverage_run.active_coverage_version, version);
        self.app.layers.show_layers_drawer = false;
    }
    fn paths(&mut self) {
        self.step("Link Profile");
        let app = &mut self.app;
        app.profile.settings.guide_auto_show = false;
        app.request_link_profile(1, 3);
        self.wait("profile", |u| u.app.profile.accepted_token.is_some());
        assert!(self.app.profile.snapshot.as_ref().unwrap().budgets[0].is_ok());
        self.step("Height solver");
        self.app.start_solve_height(1, 3);
        self.wait("height", |u| u.app.profile.height_proposal_rx.is_none());
        assert!(
            self.app.profile.height_proposal.is_some(),
            "{}",
            self.app.profile.status
        );
        self.app.profile.cancel_height_proposal();
        self.step("3D camera and terrain");
        self.app.map_3d.mock_renderer();
        self.app
            .set_map_dimension(crate::app::ui::map_3d::MapDimension::ThreeD, &self.ctx);
        self.settle();
        assert!(self.app.map_3d.active());
        self.step("3D relief");
        self.ctx.all_styles_mut(|style| style.animation_time = 0.2);
        self.click("Relief");
        self.click("3×");
        assert!(self.has("Relief 3×"));
        self.click("Relief 3×");
        self.click("1× True scale");
        assert!(self.labels.iter().any(|(label, _)| label == "Relief"));
        self.ctx.all_styles_mut(|style| style.animation_time = 0.0);
        self.step("Fresnel envelope");
        assert!(self.app.preview_fresnel());
        self.settle();
        assert!(self.app.fresnel_ready());
        self.app.cancel_link_profile();
        self.app.link_inspection.evaluate_link = None;
        self.settle();
        self.step("Reset camera");
        self.app.map_3d.turn_camera();
        assert!(!self.app.map_3d.is_north_up());
        self.click("View");
        self.click("Reset 3D Camera");
        assert!(self.app.map_3d.is_north_up());
        self.app
            .set_map_dimension(crate::app::ui::map_3d::MapDimension::TwoD, &self.ctx);
        self.settle();
        assert!(!self.app.map_3d.active());
        self.step("Coverage report");
        self.app.coverage_reports.open = true;
        self.click("Generate report");
        self.wait("report", |u| u.app.coverage_reports.generated());
        assert!(self.has("Rankings count cells with at least"));
        assert!(!self.has("[map]"));
        assert!(!self.has("Radio locations"));
        let original_selection = self.app.selection.selected_nodes.clone();
        let radio = self
            .app
            .coverage_reports
            .accepted_source()
            .unwrap()
            .nodes
            .iter()
            .find(|radio| self.has(&radio.name))
            .unwrap()
            .clone();
        self.click(&radio.name);
        assert_eq!(self.app.selection.selected_nodes, [radio.id].into());
        assert_eq!(self.app.selection.prev_selected_nodes, [radio.id].into());
        self.click_with_modifiers(&radio.name, Modifiers::CTRL);
        assert!(self.app.selection.selected_nodes.is_empty());
        self.click(&radio.name);
        self.click("Run settings");
        assert!(self.has("Cell radius"));
        self.app.coverage_reports.open = false;
        self.app.selection.selected_nodes = original_selection;
        self.settle();
        // Later scan steps use completed all-sites coverage to skip served areas.
        self.app.trigger_coverage_for_all(&self.ctx);
        self.wait("restore all-sites coverage", |u| {
            !u.app.coverage_run.is_calculating_coverage && u.app.coverage_display.cache_complete
        });
        self.step("Height study");
        self.app.open_height_study();
        self.app.height_study.lower_m = 20.;
        self.app.height_study.upper_m = 30.;
        self.app.height_study.step_m = 10.;
        self.click("Calculate");
        self.wait("height study", |u| u.app.height_study.impact_ready);
        self.app.height_study.reset_for_document();
    }
}

impl User {
    fn scans(&mut self) {
        use crate::engine::site_assumptions::{SiteScanMode, SiteScoringObjective};
        self.app.site_scan.site_workbench.locked_bounds = Some((-78.506, 43.495, -78.494, 43.505));
        self.app.site_scan.resolution_m = 300.;
        self.app.site_settings.recursion = 0;
        self.app.site_settings.factor_in_ambient_noise = false;
        self.app.site_settings.use_land_cover = true;
        for (name, skip, targets) in [
            ("Site Finder", false, false),
            ("Fill gaps", true, false),
            ("Priority target", false, true),
        ] {
            self.step(name);
            self.app.site_settings.skip_existing_coverage = skip;
            if targets {
                self.app.site_settings.objective = SiteScoringObjective::TargetPoints;
                assert!(self.app.site_scan.site_workbench.add_node_target(3));
            }
            self.app
                .start_site_finder(&self.ctx, SiteScanMode::FullQuality, None, None);
            assert!(
                self.app.site_scan.start_time.is_some(),
                "{}",
                self.app.site_scan.status
            );
            self.wait("site scan", |u| u.app.site_scan.start_time.is_none());
            assert!(
                self.app.site_finder_has_results(),
                "{}",
                self.app.site_scan.status
            );
            self.app.clear_site_finder_results();
            self.settle();
        }
        self.step("Repeater chain");
        self.app.selection.selected_nodes = [1, 3].into();
        self.app.open_repeater_path();
        self.app.repeater_path.max_hop_km = 0.8;
        self.click("Search");
        self.wait("repeater search", |u| {
            u.app.repeater_path.receiver.is_none()
        });
        assert!(
            self.app.repeater_path.plan.is_some(),
            "{}",
            self.app.repeater_path.status
        );
        self.app.selection.selected_nodes = [1, 4].into();
        self.click("Search");
        self.wait("mismatched carriers", |u| {
            u.app.repeater_path.receiver.is_none()
        });
        assert!(self.app.repeater_path.plan.is_none());
        assert!(self.app.repeater_path.status.contains("common carrier"));
        self.app.selection.selected_nodes = [2, 4].into();
        self.app.repeater_path.max_hop_km = 0.6;
        self.click("Search");
        self.wait("override carrier", |u| {
            u.app.repeater_path.receiver.is_none()
        });
        assert_eq!(
            self.app
                .repeater_path
                .plan
                .as_ref()
                .map(|p| p.frequency_mhz),
            Some(450.5),
            "{}",
            self.app.repeater_path.status
        );
        let first = self.app.mesh.next_node_id;
        self.click("Apply repeater nodes");
        assert_eq!(
            self.app.mesh.get_node(first).unwrap().radio.frequency_hz,
            Some(450_500_000)
        );
        self.app.undo(&self.ctx);
        assert!(self.app.mesh.get_node(first).is_none());
        self.app.repeater_path.open = false;
    }
    fn key(&mut self, key: egui::Key, modifiers: Modifiers) {
        for pressed in [true, false] {
            self.frame(vec![Event::Key {
                key,
                physical_key: Some(key),
                pressed,
                repeat: false,
                modifiers,
            }]);
        }
        self.settle();
    }
    fn edit(&mut self) {
        self.step("Add a radio site");
        self.app.add_node.show_add_node_dialog = true;
        self.app.add_node.lat = "43.511".into();
        self.app.add_node.lon = "-78.494".into();
        self.click("Add Node");
        let id = self.app.mesh.next_node_id - 1;
        assert_eq!(self.app.mesh.nodes().count(), 10);
        self.step("Undo and redo shortcuts");
        self.key(egui::Key::Z, Modifiers::COMMAND);
        assert!(self.app.mesh.get_node(id).is_none());
        self.key(egui::Key::Z, Modifiers::COMMAND | Modifiers::SHIFT);
        assert!(self.app.mesh.get_node(id).is_some());
        self.step("Edit a node");
        self.app.set_nodes_hidden(&[id], true);
        self.settle();
        assert!(self.app.mesh.get_node(id).unwrap().hidden);
        self.app.undo(&self.ctx);
        self.settle();
        assert!(!self.app.mesh.get_node(id).unwrap().hidden);
        self.step("Shift drag and undo");
        let position = |u: &User| {
            let n = u.app.mesh.get_node(id).unwrap();
            (n.lat, n.lon)
        };
        let old = position(self);
        let from: Pos2 = self
            .ctx
            .data_mut(|d| d.get_temp(egui::Id::new(("journey-map-node", id))))
            .unwrap();
        let to = from + egui::vec2(29., 18.);
        let button = |pos, pressed| Event::PointerButton {
            pos,
            pressed,
            modifiers: Modifiers::SHIFT,
            button: egui::PointerButton::Primary,
        };
        self.frame(vec![Event::PointerMoved(from)]);
        self.frame(vec![button(from, true)]);
        self.frame(vec![
            Event::ModifiersChanged(Modifiers::SHIFT),
            Event::PointerMoved(to),
        ]);
        self.frame(vec![button(to, false)]);
        self.settle();
        assert_ne!(position(self), old);
        self.app.undo(&self.ctx);
        assert_eq!(position(self), old);
        self.step("Second radio at the same tower");
        self.app.open_node_editor(&[id]);
        self.check_narrow_basic_node_editor();
        self.settle();
        self.app.add_site_radio(id, &self.ctx);
        self.settle();
        assert_eq!(self.app.mesh.nodes().count(), 11);
        assert!(self.app.mesh.get_node(id).unwrap().radio.site.is_some());
        self.app.node_edit.editing_node = None;
        self.settle();
        self.app.undo(&self.ctx);
        assert_eq!(self.app.mesh.nodes().count(), 10);
        assert!(self.app.mesh.get_node(id).unwrap().radio.site.is_none());
        self.app.redo(&self.ctx);
        self.settle();
        assert_eq!(self.app.mesh.nodes().count(), 11);
        assert!(self.app.mesh.get_node(id).unwrap().radio.site.is_some());
        self.step("Delete selected radio");
        self.app.selection.selected_nodes = [id].into();
        self.key(egui::Key::Delete, Modifiers::NONE);
        assert!(self.app.mesh.get_node(id).is_none());
        self.app.undo(&self.ctx);
        assert!(self.app.mesh.get_node(id).is_some());
        for (name, action) in [
            ("New", DocumentTransition::New),
            (
                "Open",
                DocumentTransition::Open {
                    path: "unopened.ridgecast".into(),
                    remember: false,
                },
            ),
            ("Close", DocumentTransition::Quit),
        ] {
            self.step(name);
            self.app.request_document_transition(&self.ctx, action);
            self.wait("unsaved work guard", |u| u.app.show_new_network_confirm);
            self.click("Cancel");
            assert!(!self.app.show_new_network_confirm);
            assert!(self.app.mesh.get_node(id).is_some());
        }
    }

    fn check_narrow_basic_node_editor(&mut self) {
        let preferences = self.app.interface_preferences.clone();
        self.app
            .interface_preferences
            .set_mode(crate::app::InterfaceMode::Basic);
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(425., 780.));
        let input = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let mut window = Rect::NOTHING;
        let mut draw = || {
            ctx.run_test_frame(input.clone(), |ui| {
                window = self.app.show_edit_node_window(ui).unwrap();
            })
        };
        for _ in 0..3 {
            draw();
        }
        let output = draw();
        self.app.interface_preferences = preferences;
        assert!(
            window.width() <= screen.width() + 1.0,
            "Editor width was {}",
            window.width()
        );
        let labels = output
            .shapes
            .iter()
            .filter_map(|shape| {
                let egui::Shape::Text(text) = &shape.shape else {
                    return None;
                };
                let bounds = text.visual_bounding_rect();
                (shape.clip_rect.intersects(bounds) && screen.contains_rect(bounds))
                    .then_some(text.galley.text())
            })
            .collect::<Vec<_>>();
        for expected in [
            "Node Role:",
            "Copy",
            "Paste",
            "Measured from",
            "Calculate out to",
            "Node Groups",
            "Edits apply now. Use File → Save to keep them.",
        ] {
            assert!(
                labels.contains(&expected),
                "Missing {expected} in {labels:?}"
            );
        }
        for hidden in [
            "Simulation frequency",
            "Repeater directory (experimental)",
            "Network analysis",
            "Map display",
        ] {
            assert!(!labels.contains(&hidden));
        }
    }
}

impl User {
    fn diagnostics(&mut self) {
        use crate::app::ui::analysis_panel::{AnalysisKindUi, AnalysisOutcome};
        use crate::graph::{
            regulatory::{Region, Screen},
            repeater::{Access, Repeater},
        };
        self.wait("pending links", |u| !u.app.link_run.is_calculating);
        self.step("Regulatory warning per carrier");
        self.ctx.data_mut(|d| {
            d.insert_temp(
                egui::Id::new("regional_screen"),
                Screen {
                    region: Region::Us,
                    ..Default::default()
                },
            )
        });
        for id in [1, 3] {
            let before = self.app.mesh.get_node(id).unwrap().clone();
            let mut after = before.clone();
            after.radio.frequency_hz = Some(915_000_000);
            after.tx_power_dbm = Some(50.);
            after.repeater = Some(Repeater {
                output_hz: 915000000,
                input_hz: 915500000,
                access: Access::Open,
            });
            self.app.mesh.update_node(id, after.clone());
            self.app
                .push_command(crate::app::NetworkCommand::NodeEdited { before, after });
        }
        self.app
            .start_analysis(&self.ctx, AnalysisKindUi::RadioCheck);
        self.wait("radio", |u| u.app.analysis.running.is_none());
        let Some(AnalysisOutcome::Radio(r)) = &self.app.analysis.outcome else {
            panic!("missing radio report")
        };
        let row = r.rows.iter().find(|r| r.id == 1).unwrap();
        assert_eq!(row.frequency_mhz, 915.);
        assert!(row.advisory.warning && row.eirp_dbm > 40.);
        self.step("Repeater conflicts");
        self.app
            .start_analysis(&self.ctx, AnalysisKindUi::RepeaterConflicts);
        self.wait("conflicts", |u| u.app.analysis.running.is_none());
        let Some(AnalysisOutcome::Repeaters(r)) = &self.app.analysis.outcome else {
            panic!("missing repeater report")
        };
        assert!(!r.rows.is_empty());
        self.app.analysis.show_window = false;
        self.step("Download controls");
        self.app.downloads.show_downloads_dialog = true;
        self.help("Work offline", "Starter scenarios stay offline");
        self.app.downloads.show_downloads_dialog = false;
        self.step("Offline source health");
        self.app.layers.show_terrain_settings_window = true;
        self.click("USGS 3DEP dynamic service");
        self.help("Test", "Turn off Work Offline");
        self.app.layers.show_terrain_settings_window = false;
        self.step("Offline invitation");
        assert!(self.app.open_shared_network_form());
        self.settle();
        assert!(self.has("Invitation link"));
        self.key(egui::Key::Escape, Modifiers::NONE);
        assert!(!self.has("Invitation link"));
    }
}

impl User {
    fn imports(&mut self) {
        self.step("Drive test import");
        std::fs::write(
            "drive.csv",
            "lat,lon,rssi,snr,source\n43.51,-78.49,-80,15,1\n43.509,-78.49,-85,10,1\n",
        )
        .unwrap();
        self.app.field_log.open = true;
        self.click("Import CSV or GPX…");
        self.wait("drive test", |u| u.has("2 readings"));
        self.click("Clear log");
        assert!(!self.has("2 readings"));
        self.app.field_log.reset();
        self.app.field_log.open = false;
        self.step("Waev station import");
        let data = serde_json::json!({"format":"waev-rf-dataset/1","region":"test","generated_at":"2026-12-02T06:39:16Z","axes":{"noise":["2026-12-01"]},
        "nodes":[{"id":"000000000000000A","lat":43.5,"lon":-78.5,"links":[{"p":"000000000000000B","ch":"915000000:62500:7","tx_rssi":-90}]},
        {"id":"000000000000000B","lat":43.505,"lon":-78.51,"links":[]}]});
        std::fs::write("waev.json", data.to_string()).unwrap();
        self.app.waev_comparison.open = true;
        self.click("Load Waev JSON…");
        self.wait("waev", |u| u.app.waev_comparison.map_preview().is_some());
        assert!(self.has("Fit Waev stations"));
        self.app.waev_comparison.reset();
    }
}
