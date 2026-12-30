use super::AnalysisOutcome;
use crate::analysis::snapshot::NodeIx;
use crate::app::RidgeCastApp;
use crate::graph::models::NodeId;
use eframe::egui;

/// Prepare the full reproducible study on its worker before accepting it.
pub(super) fn sensitivity_json(
    report: &impl serde::Serialize,
) -> Result<std::sync::Arc<String>, String> {
    serde_json::to_string_pretty(report)
        .map(std::sync::Arc::new)
        .map_err(|error| error.to_string())
}

impl RidgeCastApp {
    /// Copies to the system clipboard on a short-lived thread (clipboard access can block);
    /// ignored while a previous copy is pending. A failure surfaces via `poll_analysis`.
    pub(super) fn copy_analysis_text(
        &mut self,
        text: std::sync::Arc<String>,
        context: &egui::Context,
    ) {
        if self.analysis.clipboard_rx.is_some() {
            return;
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        self.analysis.clipboard_rx = Some(receiver);
        let context = context.clone();
        std::thread::spawn(move || {
            let result = arboard::Clipboard::new()
                .and_then(|mut clipboard| clipboard.set_text(text.as_ref().clone()))
                .map_err(|error| format!("Could not copy analysis report: {error}"));
            let _ = sender.send(result);
            context.request_repaint();
        });
    }

    /// Result table as CSV, for pasting into a report. `names` and `project_ids` are
    /// indexed by `NodeIx`, captured with the result. Runs on the worker thread.
    #[cfg(test)]
    pub(super) fn analysis_csv_for(
        outcome: &AnalysisOutcome,
        names: &[String],
        project_ids: &[NodeId],
        study: Option<&crate::analysis::readiness::ServiceStudy>,
    ) -> String {
        Self::analysis_csv_cancellable(outcome, names, project_ids, study, &Default::default())
    }

    pub(super) fn analysis_csv_cancellable(
        outcome: &AnalysisOutcome,
        names: &[String],
        project_ids: &[NodeId],
        study: Option<&crate::analysis::readiness::ServiceStudy>,
        cancel: &crate::analysis::jobs::CancellationToken,
    ) -> String {
        use crate::analysis::export;
        let name_of = |node: NodeIx| {
            names
                .get(usize::from(node))
                .map(String::as_str)
                .unwrap_or("<unknown>")
        };
        let id_of = |node: NodeIx| {
            project_ids
                .get(usize::from(node))
                .map(ToString::to_string)
                .unwrap_or_default()
        };
        match outcome {
            AnalysisOutcome::Builds(report) => super::comparison::csv(&report.table),
            AnalysisOutcome::Area(report) => super::areas::csv(report),
            AnalysisOutcome::RouteCoverage(report) => super::routes::csv(report, cancel),
            AnalysisOutcome::Repeaters(result) => crate::app::ui::repeaters::csv(result),
            AnalysisOutcome::Radio(result) => crate::app::ui::radio::report_csv(result),
            AnalysisOutcome::Connectivity(result) => export::export_connectivity_csv(result),
            AnalysisOutcome::Critical(result) => export::export_articulation_points_csv(result),
            AnalysisOutcome::Route(outcome) => export::export_route_csv(&outcome.route),
            AnalysisOutcome::Routes(routes) => {
                let mut csv = String::from("route,hops,reliability,weakest_margin_db,path\n");
                for (index, route) in routes.iter().enumerate() {
                    csv.push_str(&format!(
                        "{},{},{},{},{}\n",
                        index + 1,
                        route.hop_count,
                        route
                            .expected_reliability
                            .map(|value| format!("{value:.6}"))
                            .unwrap_or_default(),
                        route
                            .bottleneck_margin_db
                            .map(|value| format!("{value:.1}"))
                            .unwrap_or_default(),
                        route
                            .nodes
                            .iter()
                            .map(|&node| name_of(node))
                            .collect::<Vec<_>>()
                            .join(" -> ")
                    ));
                }
                csv
            }
            AnalysisOutcome::Service(result) => {
                let mut csv = format!(
                    "failed_node,failed_node_id,stranded_nodes,population_lost,facilities_lost,coverage_cells_lost,{},facility_id,facility_name,baseline_served,surviving_served,baseline_sites,surviving_sites,unavailable_reason\n",
                    export::SERVICE_COLUMNS,
                );
                let optional = |v: Option<u64>| v.map(|n| n.to_string()).unwrap_or_default();
                let facilities = result.facility_service.as_deref().unwrap_or_default();
                for i in 0..facilities.len().max(1) {
                    let service = &result.service;
                    csv.push_str(&format!(
                        "{},{},{},{},{},{},{},",
                        export::csv_field(name_of(result.failed_node)),
                        id_of(result.failed_node),
                        result.newly_disconnected_nodes.len(),
                        result
                            .population_lost
                            .map(|n| n.to_string())
                            .unwrap_or_default(),
                        optional(
                            service
                                .facilities_affected
                                .filter(|_| service.facilities_unknown == Some(0))
                                .map(|n| n as u64)
                        ),
                        optional(result.coverage_cells_lost),
                        export::service_fields(service, study, i == 0),
                    ));
                    if let Some(row) = facilities.get(i) {
                        csv.push_str(
                            &crate::analysis::facilities::service_csv_row(row, project_ids)
                                .map(export::csv_field)
                                .join(","),
                        );
                    } else {
                        csv.push_str(",,,,,,");
                    }
                    csv.push('\n');
                }
                csv
            }
            AnalysisOutcome::Candidates(candidates) => {
                let mut csv = format!(
                    "candidate,composite_score,added_coverage_cells,added_population,backbone_reachable,resilience_gain,baseline_disconnected,augmented_disconnected,route_gain,facility_gain,ranking_available,{}\n",
                    export::SERVICE_COLUMNS
                );
                for (i, candidate) in candidates.iter().enumerate() {
                    csv.push_str(&format!(
                        "{},{},{},{},{},{},{},{},{},{},{},{}\n",
                        candidate.candidate_id,
                        if candidate.ranking_available {
                            format!("{:.4}", candidate.composite_score)
                        } else {
                            String::new()
                        },
                        candidate
                            .service
                            .exact_cells()
                            .map(|n| n.to_string())
                            .unwrap_or_default(),
                        candidate
                            .service
                            .exact_population()
                            .map(|n| n.to_string())
                            .unwrap_or_default(),
                        match candidate.backbone_reachable {
                            Some(true) => "yes",
                            Some(false) => "no",
                            None => "unknown",
                        },
                        candidate.raw_metrics.resilience_gain,
                        candidate.raw_metrics.baseline_failure_disconnected,
                        candidate.raw_metrics.augmented_failure_disconnected,
                        if candidate.route_gain_available {
                            candidate.raw_metrics.new_independent_routes.to_string()
                        } else {
                            String::new()
                        },
                        if candidate.facility_gain_available {
                            candidate.raw_metrics.new_facilities_served.to_string()
                        } else {
                            String::new()
                        },
                        candidate.ranking_available,
                        export::service_fields(&candidate.service, study, i == 0)
                    ));
                }
                csv
            }
            AnalysisOutcome::Outages(report) => {
                let mut csv = format!(
                    "outage_schema,baseline,joint,group_members,removed_ids,isolated_ids,remaining_hubs,unlabeled_ids,duplicate_label_ids,blank_label_ids,{}\n",
                    export::SERVICE_COLUMNS
                );
                let ids = |nodes: &[crate::graph::models::NodeId]| {
                    nodes
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(";")
                };
                for (i, row) in report.rows.iter().enumerate() {
                    let members = row
                        .groups
                        .iter()
                        .map(|g| (g, &report.membership.groups[g]))
                        .collect::<std::collections::BTreeMap<_, _>>();
                    let inventory = |nodes: &[crate::graph::models::NodeId]| {
                        if i == 0 { ids(nodes) } else { String::new() }
                    };
                    csv.push_str(&format!(
                        "{},{},{},{},{},{},{},{},{},{},{}\n",
                        report.schema,
                        export::csv_field(&report.baseline),
                        report.joint,
                        export::csv_field(serde_json::json!(members)),
                        ids(&row.removed),
                        ids(&row.isolated),
                        ids(&row.remaining_hubs),
                        inventory(&report.membership.unlabeled),
                        inventory(&report.membership.duplicate_labels),
                        inventory(&report.membership.blank_labels),
                        export::service_fields(&row.loss, study, i == 0)
                    ));
                }
                csv
            }
            AnalysisOutcome::Sweep(result) => {
                let mut csv = format!(
                    "failed_node,failed_node_id,newly_disconnected,largest_component_after,components_after,severity,population_lost,coverage_cells_lost,{}\n",
                    export::SERVICE_COLUMNS
                );
                for (i, row) in result.rows.iter().enumerate() {
                    csv.push_str(&format!(
                        "{},{},{},{},{},{:.3},{},{},{}\n",
                        export::csv_field(name_of(row.failed_node)),
                        id_of(row.failed_node),
                        row.newly_disconnected,
                        row.largest_component_after,
                        row.components_after,
                        row.severity,
                        row.population_lost
                            .map(|n| n.to_string())
                            .unwrap_or_default(),
                        row.coverage_cells_lost
                            .map(|n| n.to_string())
                            .unwrap_or_default(),
                        export::service_fields(&row.service, study, i == 0)
                    ));
                }
                csv
            }
            AnalysisOutcome::Independent(result) => {
                let mut csv = String::from("route,hops,path,risk_groups\n");
                for (index, route) in result.routes.iter().enumerate() {
                    csv.push_str(&format!(
                        "{},{},{},{}\n",
                        index + 1,
                        route.hop_count,
                        route
                            .nodes
                            .iter()
                            .map(|&n| name_of(n))
                            .collect::<Vec<_>>()
                            .join(" -> "),
                        route.risk_groups.join(" ")
                    ));
                }
                csv
            }
            AnalysisOutcome::Failure(result) => {
                let mut csv =
                    String::from("failed_node,failed_node_id,stranded_node,stranded_node_id\n");
                let failed = format!(
                    "{},{}",
                    export::csv_field(name_of(result.failed_node)),
                    id_of(result.failed_node)
                );
                if result.newly_disconnected.is_empty() {
                    csv.push_str(&format!("{failed},,\n"));
                }
                for &node in &result.newly_disconnected {
                    csv.push_str(&format!(
                        "{failed},{},{}\n",
                        export::csv_field(name_of(node)),
                        id_of(node)
                    ));
                }
                csv
            }
        }
    }
}

#[derive(Default)]
pub(super) struct FieldInspection {
    group: usize,
    attempt: usize,
    reception: usize,
}

// Inspect one entry at a time. Even the largest imported study has constant
// per-frame cost and never needs a UI-side sort, filter or scan.
fn pick_field_index(ui: &mut egui::Ui, label: &str, index: &mut usize, len: usize) {
    let mut selected = *index + 1;
    ui.horizontal(|ui| {
        ui.label(label);
        ui.add(egui::DragValue::new(&mut selected).range(1..=len))
            .on_hover_text("Drag or type the number to inspect.");
        ui.label(format!("/ {len}"));
    });
    *index = selected.saturating_sub(1).min(len - 1);
}

fn measured(value: Option<f64>) -> String {
    value.map_or_else(|| "unknown".into(), |v| format!("{v:.2}"))
}

fn signed(error: Result<f64, &str>) -> String {
    match error {
        Ok(v) => format!("{v:+.2} dB"),
        Err(reason) => format!("unavailable ({reason})"),
    }
}

impl FieldInspection {
    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        report: &crate::analysis::observations::score::FieldReport,
    ) -> Option<(f64, f64)> {
        let mut center = None;
        let delivery = &report.delivery;
        ui.heading("Field comparison");
        ui.label(format!(
            "Receiver noise measurements checked as of {}",
            crate::timestamp::format_utc(report.evaluated_unix_seconds)
        ));
        ui.label("Received power uses heard directions only. Missing weak signals can bias these errors. Positive means overprediction.");
        ui.label(format!("Link delivery within 2 s · {} · {} unknown attempts · {} receptions without a unique eligible send",
            delivery.rate().map_or_else(||"unavailable".into(),|fraction|format!("{}/{} ({:.1}%)",delivery.delivered,delivery.eligible,100.*fraction)),
            delivery.attempts.len()-delivery.eligible,delivery.unmatched_receptions));
        ui.label("Each intended receiver counts separately. Message and acknowledgment outcomes are unknown.");
        if !delivery.attempts.is_empty() {
            pick_field_index(ui, "Attempt", &mut self.attempt, delivery.attempts.len());
            let tx = &report.records.transmissions[self.attempt];
            let result = match delivery.attempts[self.attempt] {
                Ok(Some(i)) => format!("received (reception {})", i + 1),
                Ok(None) => "miss within window".into(),
                Err(reason) => format!("unknown ({reason})"),
            };
            let source = tx.event.origins.first().map_or(0, |o| o.row);
            ui.label(format!(
                "Record {source} · {} → {} · {result}",
                tx.sender, tx.receiver
            ));
        }
        if !report.groups.is_empty() {
            pick_field_index(ui, "RSSI group", &mut self.group, report.groups.len());
            let (name, s) = &report.groups[self.group];
            ui.label(format!("{name} · n={} · bias {:+.2} · median {:+.2} · median absolute {:.2} · mean absolute {:.2} · 95th percentile absolute {:.2} dB",
                s.count,s.bias_db,s.median_db,s.median_absolute_db,s.mean_absolute_db,s.p95_absolute_db));
        } else {
            ui.label("No eligible RSSI comparisons.");
        }
        if report.rows.is_empty() {
            return None;
        }
        pick_field_index(ui, "Reception", &mut self.reception, report.rows.len());
        let row = &report.rows[self.reception];
        let rx = &report.records.receptions[self.reception];
        let origin = rx.event.origins.first().map_or(0, |o| o.row);
        ui.label(format!(
            "Source record {origin} ({} origins) · {} → {} · channel {}",
            rx.event.origins.len(),
            rx.sender.as_deref().unwrap_or("unknown"),
            rx.receiver,
            rx.event.channel.as_deref().unwrap_or("unknown")
        ));
        let p = row.prediction.as_ref().ok();
        ui.label(format!(
            "Measurement frequency {} MHz · bandwidth {} Hz",
            row.measurement
                .frequency_mhz
                .map_or_else(|| "unknown".into(), |mhz| format!("{mhz:.6}")),
            measured(row.measurement.bandwidth_hz)
        ));
        ui.label(format!(
            "RSSI {} dBm · predicted {} dBm · error {}",
            measured(row.measured_dbm),
            measured(p.map(|p| p.received_dbm)),
            signed(row.rssi_error_db)
        ));
        ui.label(format!(
            "SNR {} dB · predicted {} dB · error {}",
            measured(row.measured_snr_db),
            measured(row.predicted_snr_db),
            signed(row.snr_error_db)
        ));
        ui.label(format!(
            "Noise floors (dBm) · observed {} · modeled {} · effective {} ({})",
            measured(row.measurement.noise_dbm),
            measured(p.and_then(|p| p.modeled_floor_dbm)),
            measured(p.and_then(|p| p.effective_floor_dbm)),
            p.map_or("unknown", |p| p.noise_source)
        ));
        if let Some(noise) = row.measurement.station_noise_dbm {
            ui.label(format!("Waev receiver aggregate {noise:.2} dBm · frequency and bandwidth unknown. Excluded from comparisons."));
        }
        if let Err(reason) = &row.prediction {
            ui.label(format!("Excluded · {reason}"));
        }
        if let (Some(p), Some([tx, rx])) = (p, row.endpoints) {
            ui.label(format!(
                "#{tx} → #{rx} · {:.6} MHz · {:.0} Hz · {:.1} m · {} · {} · {}",
                p.frequency_mhz,
                p.bandwidth_hz,
                p.distance_m,
                p.terrain,
                p.method,
                p.elevation_sources
            ));
            ui.label(format!("EIRP {:.2} dBm · correction {:+.2} dB · path loss {:.2} dB · receive gain {:.2} dBi · receive loss {:.2} dB",p.eirp_dbm,p.calibration_db,p.path_loss_db,p.receive_gain_dbi,p.receive_loss_db));
            ui.horizontal_wrapped(|ui|{
                for (label,(lat,lon)) in ["Locate transmitter","Locate receiver"].into_iter().zip(p.positions){
                    if ui.button(label).on_hover_text(format!("Center the map at the evaluated position {lat:.6}, {lon:.6}. Map tile requests may reveal this area.")).clicked(){
                        center=Some((lat,lon));
                    }
                }
            });
        }
        center
    }
}
