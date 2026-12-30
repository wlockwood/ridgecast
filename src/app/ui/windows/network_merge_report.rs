use super::import_groups::common_group_names;
use super::show_import_group_picker_ui;
use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

/// How many node names the network-import report lists individually before it
/// summarizes the rest.
const MERGE_REPORTED_NAMES: usize = 20;

impl RidgeCastApp {
    /// Reports what merging another network file did: what came in, what was
    /// left alone, and anything the merge had to rewrite to fit.
    pub fn show_network_merge_report(&mut self, ui: &mut egui::Ui) {
        let Some(mut report) = self.imports.network_merge_report.take() else {
            return;
        };
        let file_name = report
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| report.path.display().to_string());
        let plural = |count: usize| if count == 1 { "" } else { "s" };

        let mut is_open = true;
        let mut close_clicked = false;
        let group_target_empty = std::cell::Cell::new(report.group_target.is_empty());
        let ctx = ui.ctx().clone();
        window_layout::fit_to_contents(
            egui::Window::new("Network Import")
            .open(&mut is_open)
            .resizable(true)
            .default_width(540.0)
            .min_width(420.0),
            &ctx,
        )
            .show(&ctx, |ui| {
                let result = &report.result;
                // The report is as long as the file made it, so OK sits below
                // it rather than at the end of a scroll.
                window_layout::scrolling_body_with_footer(
                    ui,
                    |ui| {
                if result.changed_network() {
                    ui.label(format!(
                        "Imported {} node{} from {file_name}.",
                        result.added_nodes,
                        plural(result.added_nodes)
                    ));
                } else {
                    ui.label(format!(
                        "Nothing was imported from {file_name}. Every node in it is already in this network."
                    ));
                }
                if result.added_systems > 0 {
                    ui.label(format!(
                        "Added {} system profile{}.",
                        result.added_systems,
                        plural(result.added_systems)
                    ));
                }
                if result.groups_added > 0 {
                    ui.label(format!(
                        "Imported {} node group{}.",
                        result.groups_added,
                        plural(result.groups_added)
                    ));
                }
                if result.added_links > 0 {
                    ui.label(format!(
                        "Carried over {} calculated link{}, which are being recalculated against this network's settings.",
                        result.added_links,
                        plural(result.added_links)
                    ));
                }
                if !result.added_node_ids.is_empty() {
                    ui.separator();
                    let common = common_group_names(&self.mesh, &result.added_node_ids);
                    if !common.is_empty() {
                        ui.weak(format!("Already in group(s): {}", common.join(", ")));
                    }
                    show_import_group_picker_ui(
                        ui,
                        "merge_report_group_picker",
                        &self.mesh,
                        &mut report.group_target,
                        Some(&report.default_group_suggestion),
                    );
                    group_target_empty.set(report.group_target.is_empty());
                }
                if result.added_nodes > 0 {
                    ui.label("Choose View \u{2192} Fit to Active Nodes to bring the imported sites into view.");
                }
                if let Some(frequency_mhz) = result.frequency_mismatch_mhz {
                    ui.add_space(6.0);
                    ui.colored_label(
                        egui::Color32::from_rgb(235, 160, 0),
                        format!(
                            "That file plans on {frequency_mhz:.3} MHz, but this network is on {:.3} MHz. The imported nodes are modeled on this network's frequency.",
                            self.mesh.frequency_mhz
                        ),
                    )
                    .on_hover_text(
                        "Change the operating frequency under Settings if the imported nodes should be modeled on theirs.",
                    );
                }
                if !result.renamed_systems.is_empty() {
                    ui.add_space(6.0);
                    ui.strong("Renamed system profiles");
                    ui.label(
                        "This network already had a different system profile under these IDs, so the imported ones came in under new ones.",
                    );
                    for renamed in &result.renamed_systems {
                        ui.label(format!(
                            "- {} ({} \u{2192} {})",
                            renamed.name, renamed.from_id, renamed.to_id
                        ));
                    }
                }
                if !result.skipped_nodes.is_empty() {
                    ui.add_space(6.0);
                    ui.strong(format!(
                        "{} node{} already in this network",
                        result.skipped_nodes.len(),
                        plural(result.skipped_nodes.len())
                    ));
                    ui.label(
                        "These incoming sites matched an existing inventory key or, for unbound sites, an existing name. RidgeCast kept the local sites.",
                    )
                    .on_hover_text("Use Review Inventory to update a bound site. Rename an unbound site before merging to keep both versions.");
                    for name in result.skipped_nodes.iter().take(MERGE_REPORTED_NAMES) {
                        ui.label(format!("- {name}"));
                    }
                    let extra = result
                        .skipped_nodes
                        .len()
                        .saturating_sub(MERGE_REPORTED_NAMES);
                    if extra > 0 {
                        ui.label(format!("...and {extra} more."));
                    }
                }
                if result.cleared_azimuth_targets > 0 {
                    ui.add_space(6.0);
                    ui.label(format!(
                        "{} antenna{} aimed at a node that was not imported, so the azimuth lock was dropped and the stored azimuth is used instead.",
                        result.cleared_azimuth_targets,
                        plural(result.cleared_azimuth_targets)
                    ))
                    .on_hover_text(
                        "Aim these antennas again from the node editor if they should track a node in this network.",
                    );
                }
                    },
                    |ui| {
                        let ok_label = if group_target_empty.get() {
                            "OK"
                        } else {
                            "Assign Groups & OK"
                        };
                        if ui
                            .button(ok_label)
                            .on_hover_text(if group_target_empty.get() {
                                "Dismiss this import report"
                            } else {
                                "Assign the selected node group(s) to the imported nodes and close"
                            })
                            .clicked()
                        {
                            close_clicked = true;
                        }
                    },
                );
            });
        if close_clicked {
            if !report.group_target.is_empty() && !report.result.added_node_ids.is_empty() {
                self.apply_import_group_target_to_nodes(
                    &report.result.added_node_ids,
                    &report.group_target,
                );
            }
        } else if is_open {
            self.imports.network_merge_report = Some(report);
        }
    }
}
