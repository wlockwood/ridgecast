//! Summary, node reachability, and repeater contribution views.

use super::{PacketDeliveryScope, PacketDeliveryUiResult};
use crate::analysis::packet_delivery::HexRelayMethod;
use crate::app::ui::analysis_panel::analysis_result_page;

pub(super) fn show_summary_tab(ui: &mut egui::Ui, result: &PacketDeliveryUiResult) {
    let reachable_repeaters = result.reachability.repeater_probs.len();
    let total_ingress = result
        .ingress
        .iter()
        .filter(|obs| obs.policy_accepted && obs.ingress_prob > 0.0 && !obs.is_origin_node)
        .count();

    if let Some(pt) = &result.point_outcome {
        ui.group(|ui| {
            if let Some((tlat, tlon, tname)) = &result.config.target_point {
                ui.label(
                    egui::RichText::new(format!("Target: {tname} ({tlat:.4}, {tlon:.4})")).weak(),
                );
            }
            ui.label(
                egui::RichText::new(format!(
                    "Combined Target RX Chance: {}{:.1}%",
                    if pt.exact_point_reachability { "" } else { "about " },
                    pt.combined_prob * 100.0
                ))
                .size(18.0)
                .strong(),
            );
            ui.label(format!(
                "Via covering repeaters alone: {}{:.1}% ({} repeaters evaluated)",
                if pt.exact_point_reachability { "" } else { "about " },
                pt.prob_via_repeaters * 100.0,
                pt.repeater_rows.len()
            ));
            if let Some(direct) = pt.direct_prob {
                let margin_txt = pt
                    .direct_margin_db
                    .map_or_else(|| "n/a".to_string(), |m| format!("{m:+.1} dB"));
                if pt.direct_deduplicated_as_origin_repeater {
                    ui.label(format!(
                        "Direct Origin -> Target: {:.1}% ({margin_txt}, already included as origin repeater above)",
                        direct * 100.0
                    ));
                } else {
                    ui.label(format!(
                        "Direct Origin -> Target: {:.1}% ({margin_txt}, {:.2} km)",
                        direct * 100.0,
                        pt.direct_distance_m / 1000.0
                    ));
                }
            } else if result.config.include_direct_path {
                ui.label(
                    pt.direct_rejection_reason
                        .as_deref()
                        .unwrap_or("Direct path unavailable (blocked by terrain/policy)."),
                );
            }
        });
    }

    if let Some(hex) = &result.hex_summary {
        ui.group(|ui| {
            match hex.relay_method {
                HexRelayMethod::Individual => {
                    ui.label("Each evaluated cell has at most one usable final hop.");
                }
                HexRelayMethod::Enumerated => {
                    ui.label("Map combines final hops over all possible relay outcomes.");
                }
                HexRelayMethod::Sampled { trials } => {
                    ui.label(format!("Map combines final hops over {trials} simulated relay outcomes."))
                        .on_hover_text("Each trial shares upstream link outcomes across all covering repeaters. At 2,048 trials the maximum per-cell sampling standard error is about 1.1 percentage points.");
                }
            }
            match result.config.scope {
                PacketDeliveryScope::TargetCircle => {
                    ui.label(
                        egui::RichText::new(format!(
                            "Mean Circle RX Chance (all {} hexels, incl. 0%): {:.1}%",
                            hex.total_evaluated_hexes,
                            hex.mean_prob_all * 100.0
                        ))
                        .size(17.0)
                        .strong(),
                    );
                    if let Some(mean_reached) = hex.mean_prob_reached {
                        ui.label(format!(
                            "Mean RX over reached hexels ({}/{}): {:.1}%",
                            hex.reached_hexes,
                            hex.total_evaluated_hexes,
                            mean_reached * 100.0
                        ));
                    } else {
                        ui.label("Reached hexels in circle: 0 (no reachable repeater covers this circle)");
                    }
                    ui.label(format!(
                        "Min / Median / Max: {:.1}% / {:.1}% / {:.1}% | Grid {:.0} m",
                        hex.min_prob_all.unwrap_or(0.0) * 100.0,
                        hex.median_prob_all.unwrap_or(0.0) * 100.0,
                        hex.max_prob_all.unwrap_or(0.0) * 100.0,
                        hex.grid_resolution_m,
                    ));
                    ui.label(format!(
                        "Area covered: {:.2} / {:.2} km²",
                        hex.area_reached_km2, hex.area_evaluated_km2
                    ));
                }
                _ => {
                    ui.label(
                        egui::RichText::new(format!(
                            "Covered Hexels: {} ({:.2} km²) — Mean RX {:.1}%",
                            hex.reached_hexes,
                            hex.area_reached_km2,
                            hex.mean_prob_all * 100.0
                        ))
                        .size(17.0)
                        .strong(),
                    );
                    ui.label(format!(
                        "Min / Median / Max (over evaluated cells): {:.1}% / {:.1}% / {:.1}% | Grid {:.0} m",
                        hex.min_prob_all.unwrap_or(0.0) * 100.0,
                        hex.median_prob_all.unwrap_or(0.0) * 100.0,
                        hex.max_prob_all.unwrap_or(0.0) * 100.0,
                        hex.grid_resolution_m,
                    ));
                }
            }

            ui.add_space(4.0);
            ui.label(format!(
                "Bands: ≥90%: {} | 50–90%: {} | 10–50%: {} | 0–10%: {} | Unreached (0%): {}{}",
                hex.bands.p90_plus,
                hex.bands.p50_to_90,
                hex.bands.p10_to_50,
                hex.bands.p0_to_10,
                hex.bands.zero,
                if hex.bands.unavailable_offline > 0 {
                    format!(" | RF estimate unavailable: {}", hex.bands.unavailable_offline)
                } else {
                    String::new()
                }
            ));
        });
    }

    ui.label(format!(
        "Stage 1 direct ingress links: {total_ingress} | Stage 2 reachable repeaters: {reachable_repeaters} | Graph solver: {}",
        if result.reachability.exact_graph {
            "exact edge-conditioned"
        } else {
            "simulated on dense subgraphs (* rows are estimates, about ±0.3%)"
        }
    ));
    ui.label(format!(
        "Hop reliability model · {}",
        result.config.prob_model.describe()
    ));
}

pub(super) fn show_nodes_tab(ui: &mut egui::Ui, result: &PacketDeliveryUiResult) {
    let rows = &result.reachability.node_rows;
    if rows.is_empty() {
        ui.label("No enabled non-marker nodes in network snapshot.");
        return;
    }
    let page_id = egui::Id::new("pd_nodes_page");
    let indices = analysis_result_page(ui, page_id, rows.len());
    egui::Grid::new("pd_nodes_grid")
        .striped(true)
        .show(ui, |ui| {
            ui.strong("Node");
            ui.strong("Role");
            ui.strong("Direct Margin");
            ui.strong("Direct p0");
            ui.strong("Total RX P");
            ui.strong("Min Hops");
            ui.end_row();
            for row in &rows[indices] {
                ui.label(if row.is_origin_node {
                    format!("{} (Origin)", row.display_name)
                } else {
                    row.display_name.clone()
                });
                ui.label(if row.can_relay { "Relays" } else { "RX only" });
                ui.label(
                    row.direct_margin_db
                        .map_or_else(|| "—".to_string(), |m| format!("{m:+.1} dB")),
                );
                ui.label(format!("{:.1}%", row.direct_ingress_prob * 100.0));
                ui.label(format!(
                    "{:.1}%{}",
                    row.total_rx_prob * 100.0,
                    if row.exact_reachability { "" } else { "*" }
                ));
                ui.label(
                    row.best_hop_count
                        .map_or_else(|| "—".to_string(), |h| h.to_string()),
                );
                ui.end_row();
            }
        });
}

pub(super) fn show_repeaters_tab(ui: &mut egui::Ui, result: &PacketDeliveryUiResult) {
    if let Some(pt) = &result.point_outcome {
        if pt.repeater_rows.is_empty() {
            ui.label("No reachable repeaters cover the network for this target.");
            return;
        }
        let page_id = egui::Id::new("pd_pt_repeaters_page");
        let indices = analysis_result_page(ui, page_id, pt.repeater_rows.len());
        egui::Grid::new("pd_pt_repeaters_grid")
            .striped(true)
            .show(ui, |ui| {
                ui.strong("Repeater");
                ui.strong("Node P");
                ui.strong("TX Margin");
                ui.strong("Hop p");
                ui.strong("Contribution");
                ui.end_row();
                for row in &pt.repeater_rows[indices] {
                    ui.label(&row.display_name);
                    ui.label(format!("{:.1}%", row.repeater_rx_prob * 100.0));
                    ui.label(
                        row.tx_margin_db
                            .map_or_else(|| "—".to_string(), |m| format!("{m:+.1} dB")),
                    );
                    ui.label(format!("{:.1}%", row.link_prob * 100.0));
                    ui.label(format!("{:.1}%", row.combined_contribution * 100.0));
                    ui.end_row();
                }
            });
        return;
    }

    if let Some(hex) = &result.hex_summary {
        if hex.repeater_summaries.is_empty() {
            ui.label("No reachable repeaters covered any hexels in this scope.");
            return;
        }
        let page_id = egui::Id::new("pd_hex_repeaters_page");
        let indices = analysis_result_page(ui, page_id, hex.repeater_summaries.len());
        egui::Grid::new("pd_hex_repeaters_grid")
            .striped(true)
            .show(ui, |ui| {
                ui.strong("Repeater");
                ui.strong("Node P");
                ui.strong("Hexels");
                ui.strong("Mean Contrib");
                ui.strong("Max Contrib");
                ui.end_row();
                for row in &hex.repeater_summaries[indices] {
                    ui.label(&row.display_name);
                    ui.label(format!("{:.1}%", row.repeater_rx_prob * 100.0));
                    ui.label(row.hexels_covered.to_string());
                    ui.label(format!("{:.2}%", row.mean_contribution * 100.0));
                    ui.label(format!("{:.1}%", row.max_contribution * 100.0));
                    ui.end_row();
                }
            });
    }
}
