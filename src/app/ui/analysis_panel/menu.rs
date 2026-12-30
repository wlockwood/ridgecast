use super::AnalysisKindUi;
use super::readiness::{Requirement, describe_requirements};
use crate::app::RidgeCastApp;
use eframe::egui;

fn analysis_button(ui: &mut egui::Ui, enabled: bool, label: &str, help: &str) -> egui::Response {
    ui.add_enabled(enabled, egui::Button::new(label))
        .on_hover_text(help)
        .on_disabled_hover_text(help)
}

#[cfg(test)]
#[test]
fn connected_service_legacy_ranking_button() {
    use crate::analysis::candidates::LEGACY_RANKING_HELP;
    use crate::app::test_frame::RunTestFrame;
    let ctx = egui::Context::default();
    ctx.set_pixels_per_point(2.);
    ctx.all_styles_mut(|s| {
        s.animation_time = 0.;
        s.interaction.tooltip_delay = 0.;
        s.interaction.tooltip_grace_time = 0.;
    });
    let frame = |enabled, events| {
        let mut button = None;
        let out = ctx.run_test_frame(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                button = Some(analysis_button(
                    ui,
                    enabled,
                    AnalysisKindUi::RankCandidates.title(),
                    LEGACY_RANKING_HELP,
                ));
            },
        );
        (button.unwrap(), out)
    };
    let (disabled, _) = frame(false, vec![]);
    assert_eq!(ctx.pixels_per_point(), 2.);
    assert!(!disabled.enabled());
    let pos = disabled.rect.center();
    frame(false, vec![egui::Event::PointerMoved(pos)]);
    frame(false, vec![]);
    let (_, help) = frame(false, vec![]);
    assert!(help.shapes.iter().any(
        |s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text().contains("footprint"))
    ));
    let mouse = |pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    frame(false, vec![mouse(true)]);
    assert!(!frame(false, vec![mouse(false)]).0.clicked());
    frame(true, vec![]);
    frame(true, vec![mouse(true)]);
    let (clicked, _) = frame(true, vec![mouse(false)]);
    assert!(clicked.clicked());
    clicked.request_focus();
    let enter = egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    assert!(frame(true, vec![enter]).0.clicked());
}

impl RidgeCastApp {
    /// The `Analysis` top-level menu.
    pub(crate) fn show_analysis_menu(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let experimental = self.experimental_enabled();
        ui.menu_button("Recalculate", |ui| {
            let busy = self.link_run.is_calculating || self.coverage_run.is_calculating_coverage;
            let has_links = self.mesh.nodes().any(|node| node.enabled && !node.hidden);
            let has_coverage = self.mesh.nodes().any(|node| node.enabled && !node.hidden && node.node_type != crate::graph::models::NodeType::Marker);
            for (label, links, coverage, available, hover) in [
                ("All Links and Coverage", true, true, has_links || has_coverage, "Recalculate all network links and coverage for every enabled, non-hidden radio node, regardless of selection."),
                ("All Links", true, false, has_links, "Recalculate all network links, regardless of selection."),
                ("Coverage for All Active Radio Nodes", false, true, has_coverage, "Recalculate coverage for every enabled, non-hidden radio node, regardless of selection."),
            ] {
                if ui.add_enabled(!busy && available, egui::Button::new(label)).on_hover_text(hover).on_disabled_hover_text(if busy { "Wait for the current calculation to finish." } else { "Add an enabled, non-hidden node with a radio for coverage calculations." }).clicked() {
                    if links { self.trigger_recalculation(&ctx, None); }
                    if coverage { self.trigger_coverage_for_all(&ctx); }
                    self.show_calculation_dialog = true;
                    ui.close();
                }
            }
        }).response.on_hover_text("Recalculate links and coverage across the network, regardless of selection.");
        if ui
            .button("Reports…")
            .on_hover_text("Rank nodes by modeled population or area covered and create a report.")
            .clicked()
        {
            self.coverage_reports.open = true;
            ui.close();
        }
        ui.separator();
        self.show_analysis_calculations(ui, true);

        ui.separator();
        if ui
            .button("Packet Delivery…")
            .on_hover_text("Open the Packet Delivery workbench (map-wide, single target point, or drawn target circle probability analysis).")
            .clicked()
        {
            self.open_packet_delivery_window();
            ui.close();
        }
        if experimental && ui
            .button("Traffic Simulation…")
            .on_hover_text("Send simulated messages between project radios and inspect delivery on the 2D map.")
            .clicked()
        {
            let sender = self.selection.selected_node_recency.iter().rev().copied().find(|id| {
                self.selection.selected_nodes.contains(id) && self.mesh.get_node(*id).is_some_and(|n|
                    n.enabled && n.node_type != crate::graph::models::NodeType::Marker
                )
            });
            self.packet_delivery.open_traffic(sender, &self.mesh);
            ui.close();
        }
        if experimental
            && ui
                .button("Field Evidence…")
                .on_hover_text(
                    "Review station identities in a local recording without editing the network.",
                )
                .clicked()
        {
            self.open_field_evidence();
            ui.close();
        }
        if experimental && ui.button("Drive Test…")
            .on_hover_text("Compare recorded CSV or GPX signals with cached predictions, inspect errors and optionally calibrate a radio system.")
            .clicked() {
            self.field_log.open = true;
            ui.close();
        }
        if experimental && ui
            .button("Waev Comparison (experimental)…")
            .on_hover_text("Compare imported Waev observations with the current network model. This experimental feature is still being refined; review its results before changing your network.")
            .clicked()
        {
            self.waev_comparison.open = true;
            ui.close();
        }
        if ui
            .button("Analysis Results")
            .on_hover_text("Show the results panel and the assumptions behind the last run.")
            .clicked()
        {
            self.analysis.show_window = true;
            ui.close();
        }
    }

    pub(super) fn show_analysis_calculations(
        &mut self,
        ui: &mut egui::Ui,
        include_workbenches: bool,
    ) {
        let ctx = ui.ctx().clone();
        let command = |ui: &mut egui::Ui,
                       app: &mut RidgeCastApp,
                       kind: AnalysisKindUi,
                       label: &str,
                       hover: &str| {
            // The same checklist serves both states, so the requirements are
            // visible before the command is reachable, not only after it fails.
            // Evaluated once: this runs per item on every frame the menu is open.
            let requirements = app.analysis_requirements(kind);
            let enabled = !requirements.iter().any(Requirement::blocking);
            let hover_text = describe_requirements(hover, &requirements);
            let response = analysis_button(ui, enabled, label, &hover_text);
            if response.clicked() {
                app.start_analysis(&ctx, kind);
                ui.close();
            }
        };

        let experimental = self.experimental_enabled();
        ui.menu_button("Network Health", |ui| {
            if experimental {
                command(ui,self,AnalysisKindUi::RepeaterConflicts,"Repeater Conflicts",
                    "Find common input or output channels with overlapping directional coverage. When unavailable, use the distance in Analysis Results.");
            }
            if experimental {
                command(ui,self,AnalysisKindUi::RadioCheck,"Radio Checks (experimental)",
                    "Review power and LoRa airtime for active radios. Choose a region in the analysis window. Select one destination with current links to include hop counts.");
            }
            command(
                ui,
                self,
                AnalysisKindUi::BackboneConnectivity,
                "Backbone Connectivity",
                "Check which nodes can reach the designated backbone, and in which direction.",
            );
            command(
                ui,
                self,
                AnalysisKindUi::CriticalNodes,
                "Critical Nodes / Articulation Points",
                "Find nodes whose failure would split the network.",
            );
            if experimental {
                command(
                    ui,
                    self,
                    AnalysisKindUi::NMinusOneSweep,
                    "Single-Node Failure Sweep (N-1, experimental)",
                    "Simulate node failures and rank the impact. The sweep scope can limit which nodes are tested.",
                );
                if ui.button("Shared Dependency Outages (experimental)…")
                    .on_hover_text("Preview shared towers or power feeds and test simultaneous failures in Analysis Results.").clicked(){
                    self.analysis.show_window=true;
                    self.analysis.outage.open=true;
                    ui.close();
                }
            }
        })
        .response
        .on_hover_text("Analyze connectivity and topology bottlenecks. Experimental mode adds radio checks and failure tests.");

        ui.menu_button("Routes", |ui| {
            self.analysis_route_direction_ui(ui);
            let requirements = self.analysis_requirements(AnalysisKindUi::BestPaths);
            let enabled = !requirements.iter().any(Requirement::blocking);
            let hover_text = describe_requirements(
                "Compare up to five distinct routes between the two selected nodes.",
                &requirements,
            );
            let response = ui
                .add_enabled(enabled, egui::Button::new("Best 5 Routes…"))
                .on_hover_text(hover_text.clone())
                .on_disabled_hover_text(hover_text);
            if response.clicked() {
                self.open_best_paths_dialog();
                ui.close();
            }
            command(
                ui,
                self,
                AnalysisKindUi::BestRoute,
                "Best Route",
                "Find the best route between the two selected nodes, with its weakest link \
                 and throughput.",
            );
            command(
                ui,
                self,
                AnalysisKindUi::IndependentRoutes,
                "Independent Routes",
                "Count independent routes between two nodes under the chosen independence rule.",
            );
            command(
                ui,
                self,
                AnalysisKindUi::Throughput,
                "End-to-End Throughput",
                "Estimate multi-hop throughput under three contention models.",
            );
            if include_workbenches {
                ui.separator();
                if ui
                    .button("Packet Delivery…")
                    .on_hover_text("Estimate end-to-end packet RX chance from any map point or node to a point, circle, or across the network.")
                    .clicked()
                {
                    self.open_packet_delivery_window();
                    ui.close();
                }
            }
        })
        .response
        .on_hover_text("Compare routes, throughput, and packet delivery probabilities between origins and targets.");

        ui.menu_button("Failure & Service Impact", |ui| {
            if experimental {
                command(
                    ui,
                    self,
                    AnalysisKindUi::NodeFailure,
                    "Simulate Selected Node Failure (experimental)",
                    "Show what the selected node's failure would cost, without changing the project.",
                );
            }
            command(
                ui,
                self,
                AnalysisKindUi::PopulationService,
                "Population Service",
                "Estimate population coverage under baseline and failure scenarios.",
            );
            command(
                ui,
                self,
                AnalysisKindUi::FacilityService,
                "Critical Facility Service",
                "Estimate critical facility connectivity under baseline and failure scenarios.",
            );
        })
        .response
        .on_hover_text("Estimate baseline service. Experimental mode adds selected-node failure.");

        ui.menu_button("Planning", |ui| {
            if experimental && ui.button("Compare Builds…").on_hover_text("Compare all singles and pairs from up to ten selected willing hosts. Choose connected or local service.").clicked(){
                self.analysis.show_window=true;
                self.analysis.builds.open=true;
                ui.close();
            }
            if include_workbenches {
                if ui.button("Site Finder").on_hover_text("Scan the map area to evaluate potential transmitter sites.").clicked() { self.site_scan.show_site_finder_window = true; ui.close(); }
                if ui.button("Transmitter Height Impact…")
                    .on_hover_text("Compare one enabled transmitter at different antenna heights without changing its saved settings. Show gained and lost coverage, or export an animated GIF or web page.")
                    .clicked() {
                    self.open_height_study();
                    ui.close();
                }
            }
            command(
                ui,
                self,
                AnalysisKindUi::RankCandidates,
                AnalysisKindUi::RankCandidates.title(),
                crate::analysis::candidates::LEGACY_RANKING_HELP,
            );
        })
        .response
        .on_hover_text(if include_workbenches {
            "Open Site Finder, transmitter height comparisons, and candidate site ranking."
        } else {
            "Calculate and tabulate the coverage and resilience added by candidate sites."
        });
    }
}
