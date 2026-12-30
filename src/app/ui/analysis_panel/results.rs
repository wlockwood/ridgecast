use super::{AnalysisOutcome, SweepDisplay};
use crate::analysis::disjoint::DisjointMode;
use crate::analysis::service::{Completeness, ServiceTotals};
use crate::analysis::sweep::ServiceDirection;
use crate::app::RidgeCastApp;
use eframe::egui;

const ANALYSIS_PAGE_ROWS: usize = 100;

pub(crate) fn analysis_result_page(
    ui: &mut egui::Ui,
    id: egui::Id,
    rows: usize,
) -> std::ops::Range<usize> {
    let pages = rows.div_ceil(ANALYSIS_PAGE_ROWS).max(1);
    let mut page = ui
        .data(|data| data.get_temp::<usize>(id))
        .unwrap_or(0)
        .min(pages - 1);
    if pages > 1 {
        ui.horizontal(|ui| {
            if ui
                .add_enabled(page > 0, egui::Button::new("Previous page"))
                .on_disabled_hover_text("Already on the first page.").on_hover_text("Show the preceding result rows. Paging does not change report totals or CSV output.")
                .clicked()
            {
                page -= 1;
            }
            ui.label(format!("Page {} of {pages} · {rows} rows", page + 1));
            if ui
                .add_enabled(page + 1 < pages, egui::Button::new("Next page"))
                .on_disabled_hover_text("Already on the last page.").on_hover_text("Show the next result rows. Paging does not change report totals or CSV output.")
                .clicked()
            {
                page += 1;
            }
        });
    }
    ui.data_mut(|data| data.insert_temp(id, page));
    analysis_page_range(rows, page)
}

pub(super) fn analysis_page_range(rows: usize, page: usize) -> std::ops::Range<usize> {
    let start = page.min(rows.div_ceil(ANALYSIS_PAGE_ROWS).max(1) - 1) * ANALYSIS_PAGE_ROWS;
    start..start.saturating_add(ANALYSIS_PAGE_ROWS).min(rows)
}

pub(super) fn qualified(value: Option<impl std::fmt::Display>, status: Completeness) -> String {
    match value {
        Some(v) if status == Completeness::Partial => format!("≥ {v}"),
        Some(v) => v.to_string(),
        None => "Unavailable".into(),
    }
}

fn residents(t: &ServiceTotals) -> String {
    let value = qualified(
        t.known_population.map(|n| {
            if n > 0. && n < 0.01 {
                format!("{n:.2e}")
            } else {
                format!("{n:.2}")
            }
        }),
        t.population_status,
    );
    if let (Some(total), Some(known), Some(missing)) = (
        t.affected_cells,
        t.population_known_cells,
        t.population_missing_cells,
    ) {
        format!("{value} ({known} of {total} cells, {missing} missing)")
    } else {
        value
    }
}

fn cells(t: &ServiceTotals) -> String {
    let count = qualified(t.affected_cells, t.coverage_status);
    let area = t
        .area_km2
        .map(|km| {
            if km > 0. && km < 0.001 {
                format!(" · {km:.3e} km²")
            } else {
                format!(" · {km:.3} km²")
            }
        })
        .unwrap_or_default();
    match (t.eligible_cells, t.study_cells, t.unknown_cells) {
        (Some(known), Some(study), Some(unknown)) => {
            format!("{count}{area} ({known}/{study} evaluated, {unknown} unknown)")
        }
        _ => count,
    }
}

fn facility_count(t: &ServiceTotals) -> String {
    let count = qualified(t.facilities_affected, t.facility_status);
    match (t.facilities_total, t.facilities_unknown) {
        (Some(total), Some(unknown)) => {
            format!("{count} ({total} in inventory, {unknown} unknown)")
        }
        _ => "Inventory unavailable".into(),
    }
}

pub(super) fn study_label(ui: &mut egui::Ui, t: &ServiceTotals) {
    if let (Some(radius), Some(method), Some(missing)) =
        (t.radius_m, t.method, t.missing_directions)
    {
        ui.label(format!(
            "{} · {radius:.1} m hex radius · {missing} missing directions. ≥ marks a lower bound.",
            method.label()
        ));
        if let Some(extent) = t.extent {
            ui.label(format!(
                "Study bounds · {:.5}° to {:.5}° latitude · {:.5}° to {:.5}° longitude",
                extent.min_lat, extent.max_lat, extent.min_lon, extent.max_lon
            ));
        }
    }
}

pub(super) fn sweep_table_ui(
    ui: &mut egui::Ui,
    result: &SweepDisplay,
    names: &[String],
    page: usize,
) {
    egui::Grid::new("sweep_grid")
        .striped(true)
        .num_columns(if result.has_demand { 6 } else { 4 })
        .show(ui, |ui| {
            ui.strong("Failed node");
            ui.strong("Strands");
            ui.strong("Largest piece");
            ui.strong("Pieces");
            if result.has_demand {
                ui.strong("People affected");
                ui.strong("Cells lost");
            }
            ui.end_row();
            for &index in &result.order[result.page_range(page)] {
                let row = &result.rows[index];
                ui.label(
                    names
                        .get(usize::from(row.failed_node))
                        .map_or("?", String::as_str),
                );
                ui.label(row.newly_disconnected.to_string());
                ui.label(row.largest_component_after.to_string());
                ui.label(row.components_after.to_string());
                if result.has_demand {
                    ui.label(residents(&row.service));
                    ui.label(cells(&row.service));
                }
                ui.end_row();
            }
        });
}

/// Formats bits per second with an adaptive unit; `None` (rate unknown) reads "Not available".
fn format_bps(value: Option<f64>) -> String {
    match value {
        Some(bps) if bps >= 1_000_000.0 => format!("{:.2} Mbit/s", bps / 1_000_000.0),
        Some(bps) if bps >= 1_000.0 => format!("{:.1} kbit/s", bps / 1_000.0),
        Some(bps) => format!("{bps:.0} bit/s"),
        None => "Not available".to_string(),
    }
}

impl RidgeCastApp {
    /// Renders the stored outcome as tables, using `outcome_names` and `outcome_direction` so the
    /// view matches the run that produced it rather than the live network.
    pub(super) fn analysis_result_ui(&mut self, ui: &mut egui::Ui) {
        let state = &self.analysis;
        let Some(outcome) = self.analysis.outcome.as_ref() else {
            return;
        };
        let report_key = (state.outcome_fingerprint, state.outcome_duration_ms);
        match outcome {
            AnalysisOutcome::Builds(report) => {
                super::comparison::display(ui, report, &mut self.analysis.builds.selected)
            }
            AnalysisOutcome::Area(report) => super::areas::display(ui, report),
            AnalysisOutcome::RouteCoverage(study) => {
                if let Some((index, point)) = super::routes::display(ui, study) {
                    self.analysis.route_focus = Some(index);
                    self.zoom_to_route_point(point);
                }
            }
            AnalysisOutcome::Repeaters(result) => crate::app::ui::repeaters::report(
                ui,
                result,
                &state.outcome_names,
                ui.make_persistent_id(("repeater_report", report_key)),
            ),
            AnalysisOutcome::Radio(result) => crate::app::ui::radio::report_ui(
                ui,
                result,
                &state.outcome_names,
                ui.make_persistent_id(("radio_report", report_key)),
            ),
            AnalysisOutcome::Connectivity(result) => {
                // `all_connected` in the result is always two-way, so the
                // summary is recomputed against the direction the user actually
                // asked for. Otherwise the Downlink/Uplink control would appear
                // to do nothing for this command.
                let served =
                    |status: &crate::analysis::connectivity::NodeConnectivityStatus| match state
                        .outcome_direction
                    {
                        ServiceDirection::Downlink => status.downlink_reachable,
                        ServiceDirection::Uplink => status.uplink_reachable,
                        ServiceDirection::TwoWay => status.two_way_reachable,
                    };
                let requirement = match state.outcome_direction {
                    ServiceDirection::Downlink => "downlink",
                    ServiceDirection::Uplink => "uplink",
                    ServiceDirection::TwoWay => "two-way",
                };
                let disconnected = result.disconnected_count(state.outcome_direction);
                ui.label(if disconnected == 0 {
                    format!("Every node in the analysis has {requirement} backbone service.")
                } else {
                    format!("{disconnected} node(s) lack {requirement} backbone service.")
                });
                ui.label(
                    egui::RichText::new(match result.backbone_components {
                        0 => "No backbone designated.".to_string(),
                        1 => "The backbone forms a single connected group.".to_string(),
                        n => format!(
                            "The backbone is split into {n} groups that are not mutually linked."
                        ),
                    })
                    .weak(),
                );
                ui.add_space(4.0);
                let page_id = ui.make_persistent_id(("connectivity_page", report_key));
                let rows = analysis_result_page(ui, page_id, result.statuses.len());
                egui::Grid::new("connectivity_grid")
                    .striped(true)
                    .num_columns(4)
                    .show(ui, |ui| {
                        ui.strong("Node");
                        ui.strong("Status");
                        ui.strong("Hops");
                        ui.strong("Backbone");
                        ui.end_row();
                        for status in &result.statuses[rows] {
                            ui.label(state.name_of(status.node));
                            let (text, color) = match (
                                status.two_way_reachable,
                                status.downlink_reachable,
                                status.uplink_reachable,
                            ) {
                                (true, _, _) => ("Two-way", egui::Color32::from_rgb(0, 170, 0)),
                                (_, true, false) => {
                                    ("Downlink only", egui::Color32::from_rgb(220, 160, 60))
                                }
                                (_, false, true) => {
                                    ("Uplink only", egui::Color32::from_rgb(220, 160, 60))
                                }
                                _ => ("Disconnected", egui::Color32::from_rgb(220, 90, 60)),
                            };
                            // Amber one-way states still count as served when
                            // the user only asked for that one direction.
                            let color = if served(status)
                                && color == egui::Color32::from_rgb(220, 160, 60)
                                && state.outcome_direction != ServiceDirection::TwoWay
                            {
                                egui::Color32::from_rgb(0, 170, 0)
                            } else {
                                color
                            };
                            ui.colored_label(color, text);
                            ui.label(
                                status
                                    .hop_count_to_backbone
                                    .map(|h| h.to_string())
                                    .unwrap_or_else(|| "—".to_string()),
                            );
                            ui.label(
                                status
                                    .preferred_backbone
                                    .map(|b| state.name_of(b).to_string())
                                    .unwrap_or_else(|| "—".to_string()),
                            );
                            ui.end_row();
                        }
                    });
            }
            AnalysisOutcome::Critical(result) => {
                if result.articulation_points.is_empty() {
                    ui.label(
                        "No articulation points: no single node's failure splits the mutual graph.",
                    );
                } else {
                    ui.label(format!(
                        "{} articulation point(s). {} bridge link(s).",
                        result.articulation_points.len(),
                        result.bridges.len()
                    ));
                }
                ui.add_space(4.0);
                let page_id = ui.make_persistent_id(("critical_page", report_key));
                let rows = analysis_result_page(ui, page_id, result.articulation_points.len());
                egui::Grid::new("critical_grid")
                    .striped(true)
                    .num_columns(4)
                    .show(ui, |ui| {
                        ui.strong("Node");
                        ui.strong("Strands");
                        ui.strong("Splits into");
                        ui.strong("Classification");
                        ui.end_row();
                        for point in &result.articulation_points[rows] {
                            ui.label(state.name_of(point.node));
                            ui.label(point.newly_disconnected_nodes.to_string());
                            ui.label(point.components_created.to_string());
                            if point.newly_disconnected_nodes > 0 {
                                ui.colored_label(
                                    egui::Color32::from_rgb(220, 90, 60),
                                    "Backbone-critical",
                                );
                            } else {
                                // Being an articulation point of an irrelevant
                                // component is not the same as being critical.
                                ui.label("Topology articulation point");
                            }
                            ui.end_row();
                        }
                    });
            }
            AnalysisOutcome::Outages(report) => {
                ui.label(format!(
                    "Baseline {} · {}. Only repeaters relay traffic and supply radio coverage.",
                    report.baseline,
                    if report.joint {
                        "Joint incident"
                    } else {
                        "One incident per dependency"
                    }
                ));
                ui.label(report.membership.summary());
                if let Some(row) = report.rows.first() {
                    study_label(ui, &row.loss);
                }
                for (i, row) in report.rows.iter().enumerate() {
                    ui.separator();
                    ui.strong(row.groups.join(" + "));
                    ui.label(format!(
                        "{} removed · {} surviving radios isolated · {} hubs left",
                        row.removed.len(),
                        row.isolated.len(),
                        row.remaining_hubs.len()
                    ));
                    ui.label(format!(
                        "Lost coverage {} · People {} · Facilities {}",
                        cells(&row.loss),
                        residents(&row.loss),
                        facility_count(&row.loss)
                    ));
                    for (label, nodes) in [("Removed", &row.removed), ("Isolated", &row.isolated)] {
                        if nodes.is_empty() {
                            continue;
                        }
                        let range = analysis_result_page(
                            ui,
                            ui.make_persistent_id((report_key, i, label)),
                            nodes.len(),
                        );
                        let names = nodes[range]
                            .iter()
                            .map(|id| {
                                report.names.get(id).map_or_else(
                                    || id.to_string(),
                                    |name| format!("{name} (#{id})"),
                                )
                            })
                            .collect::<Vec<_>>();
                        ui.label(format!("{label}  {}", names.join(", ")));
                    }
                }
            }
            AnalysisOutcome::Sweep(result) => {
                ui.label(format!(
                    "Failed each of {} node(s) in turn and measured what the rest of the network loses{}.",
                    result.rows.len(),
                    if result.canceled {
                        " — PARTIAL, canceled before finishing"
                    } else {
                        ""
                    }
                ));
                if let Some(first) = result.rows.first() {
                    study_label(ui, &first.service);
                }
                // Name the worst case outright: finding it is the point of the
                // sweep, and a sorted table still makes the reader do the work.
                if let Some(worst) = result.worst.map(|index| &result.rows[index]) {
                    ui.label(if worst.newly_disconnected == 0 {
                        "No single failure in this sweep strands another node.".to_string()
                    } else {
                        format!(
                            "Largest topology impact comes from losing {}. It strands {} other node(s).",
                            state.name_of(worst.failed_node),
                            worst.newly_disconnected
                        )
                    });
                }
                ui.label(
                    egui::RichText::new(
                        "Sorted by highest severity, then failed node. Strands counts nodes that lose backbone service, not counting the failed node itself; Largest piece and Pieces describe how the network fragments. CSV includes every scenario in failed-node order.",
                    )
                    .weak(),
                );
                ui.add_space(4.0);
                let page_id = ui.make_persistent_id(("sweep_page", report_key));
                let rows = analysis_result_page(ui, page_id, result.rows.len());
                sweep_table_ui(
                    ui,
                    result,
                    &state.outcome_names,
                    rows.start / ANALYSIS_PAGE_ROWS,
                );
            }
            AnalysisOutcome::Route(outcome) => {
                let route = &outcome.route;
                ui.label(format!(
                    "{} hops: {}",
                    route.hop_count,
                    route
                        .nodes
                        .iter()
                        .map(|&n| state.name_of(n))
                        .collect::<Vec<_>>()
                        .join(" -> ")
                ));
                ui.add_space(4.0);
                egui::Grid::new("route_metrics")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.strong("Bottleneck margin");
                        ui.label(
                            route
                                .bottleneck_margin_db
                                .map(|m| format!("{m:.1} dB"))
                                .unwrap_or_else(|| "Not available".to_string()),
                        );
                        ui.end_row();
                        ui.strong("Estimated reliability");
                        ui.label(
                            route
                                .expected_reliability
                                .map(|r| format!("{:.4}", r))
                                .unwrap_or_else(|| "Not available".to_string()),
                        );
                        ui.end_row();
                        ui.strong("Throughput, bottleneck bound");
                        ui.label(format_bps(outcome.throughput.bottleneck_bps));
                        ui.end_row();
                        ui.strong("Throughput, interference-aware");
                        ui.label(format_bps(outcome.throughput.interference_aware_bps));
                        ui.end_row();
                        ui.strong("Throughput, serial shared airtime");
                        ui.label(format_bps(outcome.throughput.serial_bps));
                        ui.end_row();
                    });

                ui.add_space(6.0);
                ui.strong("Weakest link on this route");
                let describe = |edge: Option<u32>| -> String {
                    match edge {
                        Some(ix) => {
                            match outcome.throughput.per_hop.iter().find(|hop| hop.edge == ix) {
                                Some(hop) => format!(
                                    "{} -> {}",
                                    state.name_of(hop.from),
                                    state.name_of(hop.to)
                                ),
                                None => format!("edge {ix}"),
                            }
                        }
                        None => "Not available".to_string(),
                    }
                };
                // Deliberately not collapsed into one score: each bottleneck
                // implies a different fix.
                egui::Grid::new("weakest_grid")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label("Lowest RF margin");
                        ui.label(describe(outcome.weakest.lowest_rf_margin_edge));
                        ui.end_row();
                        ui.label("Lowest success probability");
                        ui.label(describe(outcome.weakest.lowest_success_prob_edge));
                        ui.end_row();
                        ui.label("Lowest PHY rate");
                        ui.label(describe(outcome.weakest.lowest_phy_rate_edge));
                        ui.end_row();
                        ui.label("Highest latency");
                        ui.label(describe(outcome.weakest.highest_latency_edge));
                        ui.end_row();
                    });
            }
            AnalysisOutcome::Routes(routes) => {
                ui.label(format!("Found {} distinct route(s).", routes.len()));
                ui.add_space(4.0);
                egui::Grid::new("best_paths_grid")
                    .striped(true)
                    .num_columns(5)
                    .show(ui, |ui| {
                        ui.strong("Route");
                        ui.strong("Hops");
                        ui.strong("Reliability");
                        ui.strong("Weakest margin");
                        ui.strong("Path");
                        ui.end_row();
                        for (index, route) in routes.iter().enumerate() {
                            ui.label((index + 1).to_string());
                            ui.label(route.hop_count.to_string());
                            ui.label(
                                route
                                    .expected_reliability
                                    .map(|value| format!("{value:.4}"))
                                    .unwrap_or_else(|| "Not available".to_string()),
                            );
                            ui.label(
                                route
                                    .bottleneck_margin_db
                                    .map(|value| format!("{value:.1} dB"))
                                    .unwrap_or_else(|| "Not available".to_string()),
                            );
                            ui.label(
                                route
                                    .nodes
                                    .iter()
                                    .map(|&node| state.name_of(node))
                                    .collect::<Vec<_>>()
                                    .join(" -> "),
                            );
                            ui.end_row();
                        }
                    });
            }
            AnalysisOutcome::Independent(result) => {
                ui.label(format!(
                    "{} independent route(s) under {} independence.",
                    result.max_route_count,
                    match result.mode {
                        DisjointMode::Edge => "edge",
                        DisjointMode::Node => "node",
                        DisjointMode::Risk => "shared-risk",
                    }
                ));
                for (index, route) in result.routes.iter().enumerate() {
                    ui.label(format!(
                        "  {}. {}",
                        index + 1,
                        route
                            .nodes
                            .iter()
                            .map(|&n| state.name_of(n))
                            .collect::<Vec<_>>()
                            .join(" -> ")
                    ));
                }
                ui.add_space(4.0);
                if !result.min_cut_nodes.is_empty() {
                    ui.label(format!(
                        "Limiting nodes: {}",
                        result
                            .min_cut_nodes
                            .iter()
                            .map(|&n| state.name_of(n))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                if !result.min_cut_links.is_empty() {
                    ui.label(format!(
                        "Limiting links: {}",
                        result
                            .min_cut_links
                            .iter()
                            .map(|&(a, b)| format!("{} -> {}", state.name_of(a), state.name_of(b)))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                // Graph-disjoint routes can still share a tower or a feed, and
                // that is exactly the failure a redundancy count hides.
                if !result.shared_risk_groups.is_empty() {
                    ui.colored_label(
                        egui::Color32::from_rgb(220, 160, 60),
                        format!(
                            "These routes are not risk-independent: they share {}",
                            result.shared_risk_groups.join(", ")
                        ),
                    );
                }
                if !result.shared_nodes.is_empty() {
                    ui.colored_label(
                        egui::Color32::from_rgb(220, 160, 60),
                        format!(
                            "Shared nodes: {}",
                            result
                                .shared_nodes
                                .iter()
                                .map(|&n| state.name_of(n))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    );
                }
            }
            AnalysisOutcome::Failure(result) => {
                ui.label(format!("If {} fails:", state.name_of(result.failed_node)));
                egui::Grid::new("failure_grid")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.strong("Nodes stranded by this failure");
                        ui.label(result.newly_disconnected.len().to_string());
                        ui.end_row();
                        ui.strong("Served before -> after");
                        ui.label(format!(
                            "{} -> {}",
                            result.baseline_connected, result.surviving_connected
                        ));
                        ui.end_row();
                        ui.strong("Components before -> after");
                        ui.label(format!(
                            "{} -> {}",
                            result.components_before, result.components_after
                        ));
                        ui.end_row();
                        ui.strong("Largest surviving component");
                        ui.label(result.largest_component_after.to_string());
                        ui.end_row();
                        ui.strong("Backbone nodes remaining");
                        ui.label(result.backbone_remaining.to_string());
                        ui.end_row();
                    });
                if result.backbone_remaining == 0 {
                    ui.colored_label(
                        egui::Color32::from_rgb(220, 90, 60),
                        "This was the last backbone node, so nothing retains service.",
                    );
                }
                if !result.newly_disconnected.is_empty() {
                    ui.add_space(4.0);
                    ui.strong("Stranded nodes");
                    let page_id = ui.make_persistent_id(("stranded_page", report_key));
                    let rows = analysis_result_page(ui, page_id, result.newly_disconnected.len());
                    for &node in &result.newly_disconnected[rows] {
                        ui.label(format!("• {}", state.name_of(node)));
                    }
                }
            }
            AnalysisOutcome::Service(result) => {
                // State where each figure comes from, and show "Not available" / "Inventory
                // unavailable" rather than letting a missing input read as "nothing was affected".
                ui.label(
                    egui::RichText::new(
                        "Coverage figures come from the retained serving-node raster. Facility figures use the saved inventory and backbone-connected serving sites.",
                    )
                    .weak(),
                );
                ui.add_space(4.0);
                study_label(ui, &result.service);
                let optional_u64 = |value: Option<u64>| {
                    value
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "Not available".to_string())
                };
                egui::Grid::new("service_grid")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.strong("Failed node");
                        ui.label(state.name_of(result.failed_node));
                        ui.end_row();
                        ui.strong("Nodes stranded");
                        ui.label(result.newly_disconnected_nodes.len().to_string());
                        ui.end_row();
                        ui.strong("Population losing service");
                        ui.label(residents(&result.service));
                        ui.end_row();
                        ui.strong("Coverage cells lost");
                        ui.label(cells(&result.service));
                        ui.end_row();
                        ui.strong("Redundancy cells lost");
                        ui.label(optional_u64(result.redundancy_cells_lost));
                        ui.end_row();
                        ui.strong("Facilities losing service");
                        ui.label(facility_count(&result.service));
                        ui.end_row();
                    });
                if !result.facilities_lost.is_empty() {
                    ui.strong("Facilities losing service");
                    let page_id = ui.make_persistent_id(("lost_facilities_page", report_key));
                    let rows = analysis_result_page(ui, page_id, result.facilities_lost.len());
                    for name in &result.facilities_lost[rows] {
                        ui.label(name);
                    }
                }
                if let Some(facilities) = &result.facility_service {
                    ui.separator();
                    let page_id = ui.make_persistent_id(("facility_details_page", report_key));
                    let rows = analysis_result_page(ui, page_id, facilities.len());
                    egui::Grid::new("facility_service_details")
                        .striped(true)
                        .show(ui, |ui| {
                            ui.strong("Facility");
                            ui.strong("Baseline");
                            ui.strong("After failure");
                            ui.strong("Surviving sites");
                            ui.end_row();
                            let status = |value: Option<bool>| match value {
                                Some(true) => "Served",
                                Some(false) => "Unserved",
                                None => "Unknown",
                            };
                            for row in &facilities[rows] {
                                ui.label(format!("{} [{}]", row.name, row.id));
                                ui.label(status(row.baseline_served));
                                ui.label(status(row.surviving_served));
                                ui.label(
                                    row.surviving_serving_sites
                                        .iter()
                                        .map(|&ix| state.name_of(ix))
                                        .collect::<Vec<_>>()
                                        .join(", "),
                                );
                                ui.end_row();
                            }
                        });
                }
            }
            AnalysisOutcome::Candidates(candidates) => {
                if candidates.is_empty() {
                    ui.label("No candidate sites were selected.");
                    return;
                }
                study_label(ui, &candidates[0].service);
                if !candidates[0].ranking_available {
                    ui.label("Ranking withheld. Check weighted inputs for missing data. Candidates appear in ID order.");
                }
                ui.label(format!(
                    "{} candidates, each added independently to a baseline excluding all candidates. Scores combine available coverage, population, resilience, route and facility gains.",
                    candidates.len()
                ));
                ui.label(
                    egui::RichText::new(
                        "Scores are normalized within this run. Resilience is the reduction in total disconnected surviving fixed targets across identical baseline-node failures; route gain is an exact node-disjoint count change for the chosen pair.",
                    )
                    .weak(),
                );
                ui.add_space(4.0);
                let page_id = ui.make_persistent_id(("candidate_page", report_key));
                let rows = analysis_result_page(ui, page_id, candidates.len());
                egui::Grid::new("candidate_grid")
                    .striped(true)
                    .num_columns(8)
                    .show(ui, |ui| {
                        ui.strong("Candidate");
                        ui.strong("Score");
                        ui.strong("Local footprint gain");
                        ui.strong("New population");
                        ui.strong("On backbone");
                        ui.strong("Resilience gain");
                        ui.strong("Route gain");
                        ui.strong("Facility gain");
                        ui.end_row();
                        for candidate in &candidates[rows] {
                            ui.label(candidate.candidate_id.to_string());
                            ui.label(if candidate.ranking_available {
                                format!("{:.2}", candidate.composite_score)
                            } else {
                                "—".into()
                            });
                            ui.label(cells(&candidate.service));
                            ui.label(residents(&candidate.service));
                            ui.label(match candidate.backbone_reachable {
                                Some(true) => "Yes",
                                Some(false) => "No",
                                None => "Unknown",
                            });
                            ui.label(candidate.raw_metrics.resilience_gain.to_string());
                            ui.label(if candidate.route_gain_available {
                                candidate.raw_metrics.new_independent_routes.to_string()
                            } else {
                                "Unavailable".into()
                            });
                            ui.label(facility_count(&candidate.service));
                            ui.end_row();
                        }
                    });
            }
        }
    }
}
