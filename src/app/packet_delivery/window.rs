//! Packet Delivery workbench controls and result navigation.

use super::result_tabs::{show_nodes_tab, show_repeaters_tab, show_summary_tab};
use super::routes::{RouteNames, show_routes_tab};
use super::{
    EndpointMode, PacketDeliveryScope, PacketDeliveryState, PacketMapInteraction, PacketResultTab,
    PasteTarget,
};
use crate::app::RidgeCastApp;
use crate::app::ui::tool_guides::{self, ToolGuide};
use crate::app::ui::{drag_value, window_layout};
use crate::graph::models::{NodeId, NodeProfile, NodeType, POCKET_NODE_SYSTEM_ID};
use crate::graph::routing::MeshNetwork;
use std::sync::Arc;

impl RidgeCastApp {
    pub(crate) fn show_packet_delivery_window(&mut self, ui: &mut egui::Ui) {
        if !self.packet_delivery.analytical_active() {
            return;
        }
        let ctx = ui.ctx().clone();
        let mut open = self.packet_delivery.open;
        let mut should_run = false;
        let mut should_cancel = false;
        let mut should_clear_points = false;
        let mut should_open_traffic = false;
        let experimental = self.experimental_enabled();
        let mut copy_text: Option<Arc<String>> = None;
        let mut paste_target: Option<PasteTarget> = None;

        window_layout::fit_to_contents(
            egui::Window::new("Packet Delivery Analysis")
                .id(egui::Id::new("packet_delivery_analysis_window"))
                .open(&mut open)
                .default_width(750.0)
                .max_width(1100.0)
                .resizable(true),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Analysis Scope");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        tool_guides::button(ui, ToolGuide::PacketDelivery);
                        if experimental && ui.button("Traffic Simulation…")
                            .on_hover_text("Simulate timed traffic and radio contention on the open network.")
                            .clicked()
                        {
                            should_open_traffic = true;
                        }
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    for scope in [
                        PacketDeliveryScope::NetworkWide,
                        PacketDeliveryScope::SingleTargetPoint,
                        PacketDeliveryScope::TargetCircle,
                    ] {
                        ui.radio_value(
                            &mut self.packet_delivery.scope,
                            scope,
                            scope.label(),
                        )
                        .on_hover_text(scope.tooltip());
                    }
                });

                ui.add_space(6.0);

                // 2. Packet Origin (TX)
                ui.group(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong("Packet Origin (TX)");
                        ui.radio_value(
                            &mut self.packet_delivery.origin_mode,
                            EndpointMode::VirtualMapPoint,
                            "Map Point",
                        )
                        .on_hover_text("Transmit from any point on the map with configurable radio hardware.");
                        ui.radio_value(
                            &mut self.packet_delivery.origin_mode,
                            EndpointMode::ExistingNode,
                            "Existing Node",
                        )
                        .on_hover_text("Transmit from an existing enabled Repeater or User node in your project.");
                    });

                    match self.packet_delivery.origin_mode {
                        EndpointMode::VirtualMapPoint => {
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Lat:");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.packet_delivery.origin_lat_input)
                                        .desired_width(92.0)
                                        .hint_text("e.g. 47.6062"),
                                )
                                .on_hover_text("Origin latitude (decimal degrees, DMS, or paste a full lat, lon pair here).");
                                ui.label("Lon:");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.packet_delivery.origin_lon_input)
                                        .desired_width(92.0)
                                        .hint_text("e.g. -122.3321"),
                                )
                                .on_hover_text("Origin longitude (decimal degrees or DMS).");
                                let picking = self.packet_delivery.map_interaction == PacketMapInteraction::PickOrigin;
                                if ui
                                    .add(crate::app::ui::selection_button(picking, "Pick on Map"))
                                    .on_hover_text("Click anywhere on the map to set the Packet Origin coordinates (Esc cancels).")
                                    .clicked()
                                {
                                    self.packet_delivery.map_interaction = if picking {
                                        PacketMapInteraction::None
                                    } else {
                                        self.site_scan.site_workbench.picking_targets = false;
                                        PacketMapInteraction::PickOrigin
                                    };
                                }
                                if ui
                                    .add_enabled(
                                        self.packet_delivery.clipboard_paste_rx.is_none(),
                                        egui::Button::new("Paste"),
                                    )
                                    .on_hover_text("Paste a coordinate pair from the system clipboard into Origin Lat/Lon.")
                                    .on_disabled_hover_text("Reading system clipboard...")
                                    .clicked()
                                {
                                    paste_target = Some(PasteTarget::Origin);
                                }
                            });

                            ui.horizontal_wrapped(|ui| {
                                ui.label("Origin Radio Preset:");
                                if ui
                                    .button("Pocket Node")
                                    .on_hover_text("Load built-in Pocket Node radio settings (22 dBm, 0 dBi, 1 m AGL).")
                                    .clicked()
                                {
                                    apply_system_template_to_profile(
                                        &mut self.packet_delivery.origin_radio,
                                        crate::graph::models::SystemProfile::builtin_by_id(
                                            POCKET_NODE_SYSTEM_ID,
                                        ),
                                    );
                                }
                                if ui
                                    .button("Copy Test Radio")
                                    .on_hover_text("Copy TX power, antenna gain, height AGL, and system loss from Coverage -> Test Radio.")
                                    .clicked()
                                {
                                    self.packet_delivery.origin_radio.tx_power_dbm = self.coverage_settings.test_node.tx_power_dbm;
                                    self.packet_delivery.origin_radio.antenna_gain_dbi = self.coverage_settings.test_node.antenna_gain_dbi;
                                    self.packet_delivery.origin_radio.antenna_height_agl = self.coverage_settings.test_node.antenna_height_agl;
                                    self.packet_delivery.origin_radio.system_loss_db = self.coverage_settings.test_node.system_loss_db;
                                    self.packet_delivery.origin_radio.system_id = self.coverage_settings.test_node.system_id.clone();
                                }
                                egui::ComboBox::from_id_salt("pd_origin_system_combo")
                                    .selected_text(
                                        self.packet_delivery
                                            .origin_radio
                                            .system_id
                                            .as_ref()
                                            .and_then(|id| {
                                                self.mesh
                                                    .get_system(id)
                                                    .or_else(|| crate::graph::models::SystemProfile::builtin_by_id(id))
                                            })
                                            .map_or("Custom", |s| s.name.as_str()),
                                    )
                                    .show_ui(ui, |ui| {
                                        for sys in self.mesh.available_systems() {
                                            let selected = self.packet_delivery.origin_radio.system_id.as_deref() == Some(sys.id.as_str());
                                            if ui
                                                .selectable_label(selected, &sys.name)
                                                .on_hover_text("Apply this system profile's TX power, gain, height, and system loss.")
                                                .clicked()
                                            {
                                                apply_system_template_to_profile(&mut self.packet_delivery.origin_radio, Some(sys));
                                            }
                                        }
                                    })
                                    .response
                                    .on_hover_text("Choose a hardware system preset for the virtual Origin radio.");
                            });

                            ui.horizontal_wrapped(|ui| {
                                let mut tx_pwr = self.packet_delivery.origin_radio.tx_power_dbm.unwrap_or(22.0);
                                ui.label("TX Power (dBm):");
                                if ui
                                    .add(drag_value(&mut tx_pwr).speed(0.5).range(-10.0..=50.0))
                                    .on_hover_text("Conducted output power of the origin radio in dBm, before feedline loss and antenna gain. Raising it strengthens the predicted received signal, but does not remove terrain obstructions or guarantee reception.")
                                    .changed()
                                {
                                    self.packet_delivery.origin_radio.tx_power_dbm = Some(tx_pwr.clamp(-10.0, 50.0));
                                }

                                let mut gain = self.packet_delivery.origin_radio.antenna_gain_dbi.unwrap_or(0.0);
                                ui.label("Gain (dBi):");
                                if ui
                                    .add(drag_value(&mut gain).speed(0.2).range(-10.0..=30.0))
                                    .on_hover_text("Gain of the origin antenna in dBi (relative to an isotropic radiator). Added to the transmit power; a whip is typically 0–3 dBi, a directional antenna much more.")
                                    .changed()
                                {
                                    self.packet_delivery.origin_radio.antenna_gain_dbi = Some(gain.clamp(-10.0, 30.0));
                                }

                                let mut agl = self.packet_delivery.origin_radio.antenna_height_agl.unwrap_or(1.5);
                                ui.label("Height AGL (m):");
                                if ui
                                    .add(drag_value(&mut agl).speed(0.2).range(0.5..=200.0))
                                    .on_hover_text("Origin antenna height above ground in meters.")
                                    .changed()
                                {
                                    self.packet_delivery.origin_radio.antenna_height_agl = Some(agl.clamp(0.5, 200.0));
                                }

                                let mut loss = self.packet_delivery.origin_radio.system_loss_db.unwrap_or(2.0);
                                ui.label("Loss (dB):");
                                if ui
                                    .add(drag_value(&mut loss).speed(0.2).range(0.0..=20.0))
                                    .on_hover_text("Total feedline, connector and other system loss at the origin in dB. Subtracted from the transmit power, so a larger value weakens every link.")
                                    .changed()
                                {
                                    self.packet_delivery.origin_radio.system_loss_db = Some(loss.clamp(0.0, 20.0));
                                }
                            });
                        }
                        EndpointMode::ExistingNode => {
                            show_node_selector(
                                ui,
                                "pd_origin_node_combo",
                                &self.mesh,
                                &mut self.packet_delivery.origin_node_id,
                                "Select which existing network node sends the initial packet.",
                            );
                        }
                    }
                });

                // 3. Target (RX) section
                match self.packet_delivery.scope {
                    PacketDeliveryScope::NetworkWide => {
                        ui.add_space(4.0);
                        ui.group(|ui| {
                            ui.strong("Target Hexel Receiver (RX)");
                            show_target_rx_radio_controls(ui, &mut self.packet_delivery);
                        });
                    }
                    PacketDeliveryScope::SingleTargetPoint => {
                        ui.add_space(4.0);
                        ui.group(|ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.strong("Target Point (RX)");
                                ui.radio_value(
                                    &mut self.packet_delivery.target_mode,
                                    EndpointMode::VirtualMapPoint,
                                    "Map Point",
                                )
                                .on_hover_text("Evaluate packet reception at an arbitrary map coordinate.");
                                ui.radio_value(
                                    &mut self.packet_delivery.target_mode,
                                    EndpointMode::ExistingNode,
                                    "Existing Node",
                                )
                                .on_hover_text("Evaluate packet reception at an existing node in your project.");
                            });
                            match self.packet_delivery.target_mode {
                                EndpointMode::VirtualMapPoint => {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label("Lat:");
                                        ui.add(
                                            egui::TextEdit::singleline(&mut self.packet_delivery.target_lat_input)
                                                .desired_width(92.0)
                                                .hint_text("e.g. 47.6205"),
                                        )
                                        .on_hover_text("Target latitude (or full lat, lon pair).");
                                        ui.label("Lon:");
                                        ui.add(
                                            egui::TextEdit::singleline(&mut self.packet_delivery.target_lon_input)
                                                .desired_width(92.0)
                                                .hint_text("e.g. -122.3493"),
                                        )
                                        .on_hover_text("Target longitude in decimal degrees (negative is west), for example -122.3493.");
                                        let picking = self.packet_delivery.map_interaction == PacketMapInteraction::PickTargetPoint;
                                        if ui
                                            .add(crate::app::ui::selection_button(picking, "Pick on Map"))
                                            .on_hover_text("Click anywhere on the map to set the Single Target Point coordinates (Esc cancels).")
                                            .clicked()
                                        {
                                            self.packet_delivery.map_interaction = if picking {
                                                PacketMapInteraction::None
                                            } else {
                                                self.site_scan.site_workbench.picking_targets = false;
                                                PacketMapInteraction::PickTargetPoint
                                            };
                                        }
                                        if ui
                                            .add_enabled(
                                                self.packet_delivery.clipboard_paste_rx.is_none(),
                                                egui::Button::new("Paste"),
                                            )
                                            .on_hover_text("Paste target coordinates from the clipboard.")
                                            .on_disabled_hover_text("Reading system clipboard...")
                                            .clicked()
                                        {
                                            paste_target = Some(PasteTarget::TargetPoint);
                                        }
                                    });
                                    show_target_rx_radio_controls(ui, &mut self.packet_delivery);
                                }
                                EndpointMode::ExistingNode => {
                                    show_node_selector(
                                        ui,
                                        "pd_target_node_combo",
                                        &self.mesh,
                                        &mut self.packet_delivery.target_node_id,
                                        "Choose the existing node whose reception chance should be estimated.",
                                    );
                                }
                            }
                            ui.checkbox(
                                &mut self.packet_delivery.include_direct_path,
                                "Include direct Origin -> Target path",
                            )
                            .on_hover_text("Include the single radio hop from the origin to the target alongside delivery through intermediate repeaters.");
                        });
                    }
                    PacketDeliveryScope::TargetCircle => {
                        ui.add_space(4.0);
                        ui.group(|ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.strong("Target Circle (RX Area)");
                                let drawing = matches!(
                                    self.packet_delivery.map_interaction,
                                    PacketMapInteraction::DrawTargetCircle { .. }
                                );
                                if ui
                                    .add(crate::app::ui::selection_button(drawing, "Draw Circle on Map"))
                                    .on_hover_text("Click and drag (or click center then edge) on the map to draw the target circle (Esc cancels).")
                                    .clicked()
                                {
                                    self.packet_delivery.map_interaction = if drawing {
                                        PacketMapInteraction::None
                                    } else {
                                        self.site_scan.site_workbench.picking_targets = false;
                                        PacketMapInteraction::DrawTargetCircle {
                                            center: None,
                                            dragging: false,
                                        }
                                    };
                                }
                                if ui
                                    .add_enabled(
                                        self.packet_delivery.clipboard_paste_rx.is_none(),
                                        egui::Button::new("Paste Center"),
                                    )
                                    .on_hover_text("Paste circle center coordinates from the system clipboard.")
                                    .on_disabled_hover_text("Reading system clipboard...")
                                    .clicked()
                                {
                                    paste_target = Some(PasteTarget::CircleCenter);
                                }
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Center Lat:");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.packet_delivery.circle_center_lat_input)
                                        .desired_width(92.0)
                                        .hint_text("e.g. 47.6150"),
                                )
                                .on_hover_text("Target circle center latitude (or lat, lon pair).");
                                ui.label("Lon:");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.packet_delivery.circle_center_lon_input)
                                        .desired_width(92.0)
                                        .hint_text("e.g. -122.3400"),
                                )
                                .on_hover_text("Longitude of the target circle's center in decimal degrees (negative is west), for example -122.3400.");
                                ui.label("Radius (m):");
                                ui.add(
                                    drag_value(&mut self.packet_delivery.circle_radius_m)
                                        .speed(25.0)
                                        .range(50.0..=200_000.0),
                                )
                                .on_hover_text("Radius of the target circle in meters (50 m to 200 km). The result is reported per hex cell inside the circle; very large circles automatically use coarser cells to stay fast.");
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Quick Radius:");
                                for (r_m, label) in [
                                    (250.0, "250 m"),
                                    (500.0, "500 m"),
                                    (1000.0, "1 km"),
                                    (2000.0, "2 km"),
                                    (5000.0, "5 km"),
                                ] {
                                    if ui
                                        .add(crate::app::ui::selection_button(
                                            (self.packet_delivery.circle_radius_m - r_m).abs() < 1.0,
                                            label,
                                        ))
                                        .on_hover_text(format!("Set target circle radius to {label}."))
                                        .clicked()
                                    {
                                        self.packet_delivery.circle_radius_m = r_m;
                                    }
                                }
                            });
                            show_target_rx_radio_controls(ui, &mut self.packet_delivery);
                        });
                    }
                }

                ui.add_space(4.0);

                // 4. Policy & Grid Settings
                egui::CollapsingHeader::new("Grid & Link Reliability Settings")
                    .default_open(false)
                    .show(ui, |ui| {
                        if self.packet_delivery.scope != PacketDeliveryScope::SingleTargetPoint {
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Hex Grid:");
                                for (res, label, tip) in [
                                    (200.0, "Draft", "Request a 200 m cell radius for a quick estimate."),
                                    (50.0, "Planning", "Request a 50 m cell radius to balance detail and calculation time."),
                                    (15.0, "Detailed", "Request a 15 m cell radius for finer detail. Calculation usually takes longer."),
                                ] {
                                    let active = (self.packet_delivery.hex_resolution_m - res).abs() < 0.1;
                                    if ui
                                        .add(crate::app::ui::selection_button(active, label))
                                        .on_hover_text(tip)
                                        .clicked()
                                    {
                                        self.packet_delivery.hex_resolution_m = res;
                                    }
                                }
                            });
                            crate::app::units::height_input(
                                ui,
                                self.unit_system,
                                &mut self.packet_delivery.hex_resolution_m,
                                10.0..=500.0,
                                "Requested cell radius",
                                1.0,
                                "Set the distance from each cell center to its corner. Smaller cells show more detail and take longer.",
                            );
                            if let Some(circle) = self.packet_delivery.display_circle() {
                                let requested = self.packet_delivery.hex_resolution_m;
                                let effective = crate::analysis::packet_delivery::effective_circle_hex_resolution_at(requested, circle);
                                if effective > requested {
                                    ui.colored_label(
                                        ui.visuals().warn_fg_color,
                                        format!("Requested {} · This circle will use {}",
                                            self.unit_system.height(requested), self.unit_system.height(effective)),
                                    )
                                    .on_hover_text("This circle needs larger cells to stay within the cell limit. Your requested cell size is kept for smaller runs.");
                                }
                            }
                        }

                        ui.horizontal_wrapped(|ui| {
                            ui.label("Min Fade Margin (dB):");
                            ui.add(drag_value(&mut self.packet_delivery.minimum_margin_db).speed(0.5).range(-30.0..=60.0))
                                .on_hover_text("Exclude individual hops below this fade margin. Raising it can remove routes.");
                            ui.label("Min Hop Success (%):");
                            ui.add(drag_value(&mut self.packet_delivery.minimum_success_percent).speed(1.0).range(0.0..=99.0))
                                .on_hover_text("Discard individual links whose success probability falls below this percentage.");
                            ui.label("Max Hop Success (%):");
                            ui.add(drag_value(&mut self.packet_delivery.maximum_success_percent).speed(0.1).range(50.0..=100.0).max_decimals(1))
                                .on_hover_text("Cap each radio hop's estimated success, including ingress and the final hop. The 99% default allows for losses beyond predicted fade margin. Set 100% to use the uncapped curve, then rerun Packet Delivery.");
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Logistic Midpoint (dB):");
                            ui.add(drag_value(&mut self.packet_delivery.logistic_midpoint_db).speed(0.25).range(-10.0..=30.0))
                                .on_hover_text("Fade margin at which single-hop packet success is 50% (RidgeCast default: 3.0 dB).");
                            ui.label("Steepness:");
                            ui.add(drag_value(&mut self.packet_delivery.logistic_steepness).speed(0.05).range(0.1..=5.0))
                                .on_hover_text("Raise this to increase estimated success above the midpoint and decrease it below the midpoint. At the midpoint, success stays at 50% before the cap.");
                        });
                    })
                    .header_response
                    .on_hover_text("Adjust hexel resolution, fade-margin cutoff, and hop probability model parameters.");

                ui.add_space(6.0);

                // 5. Action bar
                ui.horizontal_wrapped(|ui| {
                    if self.packet_delivery.running {
                        if ui
                            .button("Cancel")
                            .on_hover_text("Cancel the running Packet Delivery calculation.")
                            .clicked()
                        {
                            should_cancel = true;
                        }
                        ui.spinner();
                    } else if ui
                        .button(egui::RichText::new("Run Packet Delivery").strong())
                        .on_hover_text("Run the 3-stage Packet Delivery estimate using the active network, terrain, and settings.")
                        .clicked()
                    {
                        should_run = true;
                    }

                    if ui.button("Clear test points")
                        .on_hover_text("Remove packet origin, target, and circle. This cancels any active packet calculation, clears its results, and restores the underlying coverage map.")
                        .clicked()
                    {
                        should_clear_points = true;
                    }

                    let has_overlay = self.packet_delivery.available_overlay(self.packet_delivery_context()).is_some();
                    if self.packet_delivery.show_overlay && !has_overlay {
                        self.packet_delivery.hide_probability_overlay();
                    }
                    if has_overlay && ui.checkbox(
                                &mut self.packet_delivery.show_overlay,
                                "Show probability map overlay",
                            )
                            .on_hover_text("Temporarily replace the RF coverage layer with this run's probability hexels. Turn this off or close Packet Delivery to restore RF coverage.")
                            .changed() {
                        if self.packet_delivery.show_overlay {
                            if std::mem::take(&mut self.height_study.show_impact) {
                                self.coverage_display.mesh_cache.reset();
                            }
                        } else {
                            self.packet_delivery.hide_probability_overlay();
                        }
                    }

                    if let Some(result) = &self.packet_delivery.last_result {
                        if result.routes.is_some()
                            && self.packet_delivery.matches_result(result, self.packet_delivery_context())
                        {
                            ui.checkbox(&mut self.packet_delivery.show_route, "Show route on map")
                                .on_hover_text("Draw the selected source-to-target route as dashed directional links. The first matching route is selected automatically.");
                        }
                        if ui
                            .add_enabled(
                                self.packet_delivery.clipboard_copy_rx.is_none(),
                                egui::Button::new("Copy as CSV"),
                            )
                            .on_hover_text("Copy the node and repeater breakdown tables to the clipboard as CSV.")
                            .on_disabled_hover_text("Copying report...")
                            .clicked()
                        {
                            copy_text = Some(result.csv_report.clone());
                        }
                        if ui
                            .add_enabled(
                                self.packet_delivery.clipboard_copy_rx.is_none(),
                                egui::Button::new("Copy report JSON"),
                            )
                            .on_hover_text("Copy the last run's settings, summary, and node results as JSON.")
                            .on_disabled_hover_text("Copying report...")
                            .clicked()
                        {
                            copy_text = Some(result.json_report.clone());
                        }
                    }
                });

                // Progress / status / errors
                if let Some((done, total)) = self.packet_delivery.progress
                    && self.packet_delivery.running
                {
                    let frac = (done as f32 / total.max(1) as f32).clamp(0.0, 1.0);
                    ui.add(egui::ProgressBar::new(frac).text(&self.packet_delivery.status))
                        .on_hover_text("Progress of the active background Packet Delivery calculation.");
                } else if !self.packet_delivery.status.is_empty() {
                    ui.label(&self.packet_delivery.status);
                }
                if !self.packet_delivery.clipboard_status.is_empty() {
                    ui.label(egui::RichText::new(&self.packet_delivery.clipboard_status).small().weak());
                }
                if let Some(err) = &self.packet_delivery.error {
                    ui.colored_label(egui::Color32::from_rgb(235, 90, 90), err);
                }

                // 6. Results & Staleness Banner
                if let Some(result) = self.packet_delivery.last_result.clone() {
                    ui.separator();
                    if !self.packet_delivery.matches_result(&result, self.packet_delivery_context()) {
                        ui.colored_label(
                            egui::Color32::from_rgb(245, 180, 70),
                            "⚠ Inputs changed since this run. Run Packet Delivery again to refresh results.",
                        );
                    }
                    if !result.warnings.is_empty() {
                        for warn in &result.warnings {
                            ui.colored_label(egui::Color32::from_rgb(245, 180, 70), format!("⚠ {warn}"));
                        }
                    }

                    ui.horizontal_wrapped(|ui| {
                        if result.routes.is_some() {
                            ui.selectable_value(
                                &mut self.packet_delivery.result_tab,
                                PacketResultTab::Routes,
                                "Routes",
                            )
                            .on_hover_text("Compare complete delivery paths and filter them by the first or last repeater. Select a path to trace it on the map.");
                        }
                        ui.selectable_value(
                            &mut self.packet_delivery.result_tab,
                            PacketResultTab::Summary,
                            "Summary",
                        )
                        .on_hover_text("Show headline delivery probabilities, bands, and scope statistics.");
                        ui.selectable_value(
                            &mut self.packet_delivery.result_tab,
                            PacketResultTab::IngressAndNodes,
                            format!("Nodes & Ingress ({})", result.reachability.node_rows.len()),
                        )
                        .on_hover_text("See which nodes can hear the origin directly and the estimated chance of reaching each node through the network.");
                        ui.selectable_value(
                            &mut self.packet_delivery.result_tab,
                            PacketResultTab::Repeaters,
                            "Covering Repeaters",
                        )
                        .on_hover_text("See which repeaters help deliver packets to the selected target or map area.");
                    });
                    ui.add_space(4.0);

                    match self.packet_delivery.result_tab {
                        PacketResultTab::Summary => show_summary_tab(ui, &result),
                        PacketResultTab::Routes => {
                            if let Some(routes) = &result.routes {
                                show_routes_tab(
                                    ui, routes, &mut self.packet_delivery.route_selection, result.config.scope,
                                    RouteNames { mesh: &self.mesh, settings: &self.shortname },
                                );
                            }
                        }
                        PacketResultTab::IngressAndNodes => show_nodes_tab(ui, &result),
                        PacketResultTab::Repeaters => show_repeaters_tab(ui, &result),
                    }
                }
            });
        });

        if !open {
            self.packet_delivery.close_window();
            ctx.request_repaint();
        }
        if should_open_traffic {
            let sender = self.selection.selected_node_recency.last().copied();
            self.packet_delivery.open_traffic(sender, &self.mesh);
        }
        self.packet_delivery.map_interaction = self.packet_delivery.active_map_interaction();
        if should_clear_points {
            self.packet_delivery.clear_test_points();
            ctx.request_repaint();
            return;
        }
        if should_cancel {
            self.packet_delivery.cancel_run();
        }
        if should_run {
            self.start_packet_delivery(&ctx);
        }
        if let Some(text) = copy_text {
            self.start_clipboard_copy(text, &ctx);
        }
        if let Some(target) = paste_target {
            self.start_clipboard_paste(target, &ctx);
        }
    }
}

pub(super) fn show_target_rx_radio_controls(ui: &mut egui::Ui, state: &mut PacketDeliveryState) {
    ui.checkbox(
        &mut state.use_coverage_test_radio_for_target,
        "Use Coverage Test Radio at Target",
    )
    .on_hover_text(
        "Assume the Coverage panel's Test Radio receives packets at the target coordinates.",
    );
    if !state.use_coverage_test_radio_for_target {
        ui.horizontal_wrapped(|ui| {
            let mut sens = state.target_radio.rx_sensitivity_dbm.unwrap_or(-100.0);
            ui.label("RX Sens (dBm):");
            if ui
                .add(drag_value(&mut sens).speed(0.5).range(-150.0..=-50.0))
                .on_hover_text("Target receiver rated sensitivity in dBm (ambient noise floor still dominates when higher).")
                .changed()
            {
                state.target_radio.rx_sensitivity_dbm = Some(sens.clamp(-150.0, -50.0));
            }
            let mut gain = state.target_radio.antenna_gain_dbi.unwrap_or(0.0);
            ui.label("Gain (dBi):");
            if ui
                .add(drag_value(&mut gain).speed(0.2).range(-10.0..=30.0))
                .on_hover_text("Gain of the target receiver's antenna in dBi (relative to an isotropic radiator). Added to the received signal.")
                .changed()
            {
                state.target_radio.antenna_gain_dbi = Some(gain.clamp(-10.0, 30.0));
            }
            let mut agl = state.target_radio.antenna_height_agl.unwrap_or(1.5);
            ui.label("Height AGL (m):");
            if ui
                .add(drag_value(&mut agl).speed(0.2).range(0.5..=200.0))
                .on_hover_text("Target receiver antenna height above ground in meters.")
                .changed()
            {
                state.target_radio.antenna_height_agl = Some(agl.clamp(0.5, 200.0));
            }
            let mut loss = state.target_radio.system_loss_db.unwrap_or(2.0);
            ui.label("Loss (dB):");
            if ui
                .add(drag_value(&mut loss).speed(0.2).range(0.0..=20.0))
                .on_hover_text("Total feedline, connector and other system loss at the target receiver in dB. Subtracted from the received signal, so a larger value makes the target harder to reach.")
                .changed()
            {
                state.target_radio.system_loss_db = Some(loss.clamp(0.0, 20.0));
            }
        });
    }
}

fn show_node_selector(
    ui: &mut egui::Ui,
    combo_id: &str,
    mesh: &MeshNetwork,
    selected: &mut Option<NodeId>,
    tooltip: &str,
) {
    let mut nodes: Vec<_> = mesh
        .nodes()
        .filter(|node| node.enabled && !node.hidden && node.node_type != NodeType::Marker)
        .collect();
    nodes.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));

    let selected_label = selected.and_then(|id| mesh.get_node(id)).map_or_else(
        || "Select a node...".to_string(),
        |n| format!("{} ({:?})", n.name, n.node_type),
    );

    egui::ComboBox::from_id_salt(combo_id)
        .selected_text(selected_label)
        .show_ui(ui, |ui| {
            for node in nodes {
                let text = if node.name.trim().is_empty() {
                    format!("Node {} ({:?})", node.id, node.node_type)
                } else {
                    format!("{} ({:?})", node.name, node.node_type)
                };
                if ui
                    .selectable_label(*selected == Some(node.id), text)
                    .on_hover_text(format!(
                        "{tooltip} This radio is at {:.5}°, {:.5}°.",
                        node.lat, node.lon
                    ))
                    .clicked()
                {
                    *selected = Some(node.id);
                }
            }
        })
        .response
        .on_hover_text(tooltip);
}

fn apply_system_template_to_profile(
    profile: &mut NodeProfile,
    sys: Option<&crate::graph::models::SystemProfile>,
) {
    if let Some(s) = sys {
        profile.system_id = Some(s.id.clone());
        profile.tx_power_dbm = Some(s.tx_power_dbm);
        profile.rx_sensitivity_dbm = Some(s.rx_sensitivity_dbm);
        profile.antenna_gain_dbi = Some(s.antenna_gain_dbi);
        profile.antenna_height_agl = Some(s.antenna_height_agl);
        profile.system_loss_db = Some(s.system_loss_db);
    }
}
