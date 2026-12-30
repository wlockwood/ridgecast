use super::*;

impl RidgeCastApp {
    /// The "Add Node" window: a single node from typed or pasted coordinates, recorded as one
    /// undoable command. Parse errors surface in the error dialog and leave the window open.
    pub(crate) fn show_add_node_dialog(&mut self, ui: &mut egui::Ui) {
        let warning_id = egui::Id::new("add_node_coordinate_warnings");
        let hint_id = egui::Id::new("add_node_paste_hint_deadline");
        if !self.can_edit_shared_nodes() {
            self.add_node.show_add_node_dialog = false;
            self.clipboard_tasks.cancel_add_node_paste();
            ui.ctx().data_mut(|data| {
                data.remove::<(
                    String,
                    String,
                    crate::app::ui::coordinates::CoordinateWarnings,
                )>(warning_id);
                data.remove::<f64>(hint_id);
            });
            return;
        }
        if !self.add_node.show_add_node_dialog {
            return;
        }
        if let Some(reply) = self
            .clipboard_tasks
            .poll_add_node_paste(&self.add_node.lat, &self.add_node.lon)
        {
            match reply {
                Ok((lat, lon)) => {
                    self.add_node.lat = lat.to_string();
                    self.add_node.lon = lon.to_string();
                }
                Err(error) => {
                    self.error_dialog = Some(
                        if error.starts_with("Could not access")
                            || error.starts_with("Clipboard does not")
                            || error.starts_with("Clipboard worker")
                        {
                            error
                        } else {
                            coordinate_error(&error)
                        },
                    );
                }
            }
        }
        let mut is_open = true;
        let mut add_node = None;
        let mut warnings = ui.ctx().data_mut(|data| {
            data.get_temp::<(
                String,
                String,
                crate::app::ui::coordinates::CoordinateWarnings,
            )>(warning_id)
        });
        if warnings
            .as_ref()
            .is_some_and(|(lat, lon, _)| lat != &self.add_node.lat || lon != &self.add_node.lon)
        {
            warnings = None;
        }
        let pasted_pair = ui.input(|input| {
            input.events.iter().any(|event| match event {
                egui::Event::Paste(text) if text.len() <= 512 => {
                    crate::app::ui::coordinates::parse_coordinate_pair(text).is_ok()
                }
                _ => false,
            })
        });
        window_layout::fit_to_contents(
            egui::Window::new("Add Node")
                .open(&mut is_open)
                .default_width(360.0),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.label("Enter a location to add a node or center the map. Mix decimal degrees and degrees/minutes/seconds as needed. Use +/− or N/S and E/W for direction; signs and letters must agree.");
                ui.horizontal(|ui| {
                    ui.label("Latitude:");
                    let response = ui.text_edit_singleline(&mut self.add_node.lat)
                        .on_hover_text("Latitude in decimal degrees, degrees/minutes, or DMS (e.g. 45°57'10\"N). Use S or a minus sign for south. Paste a full pair here when Longitude is empty.");
                    if pasted_pair && response.has_focus() && response.changed() {
                        let deadline = ui.input(|input| input.time) + 5.0;
                        ui.ctx().data_mut(|data| data.insert_temp(hint_id, deadline));
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Longitude:");
                    let response = ui.text_edit_singleline(&mut self.add_node.lon)
                        .on_hover_text("Longitude in decimal degrees, degrees/minutes, or DMS (e.g. 123°56'19\"W). Use W or a minus sign for west.");
                    if pasted_pair && response.has_focus() && response.changed() {
                        let deadline = ui.input(|input| input.time) + 5.0;
                        ui.ctx().data_mut(|data| data.insert_temp(hint_id, deadline));
                    }
                });
                ui.horizontal(|ui| {
                    let paste = ui
                        .add_enabled(!self.clipboard_tasks.add_node_paste_pending(), egui::Button::new("Paste and Parse"))
                        .on_hover_text("Read a latitude and longitude pair from the clipboard and fill the fields. Decimal degrees and degrees/minutes/seconds are supported.")
                        .on_disabled_hover_text("Reading coordinates from the clipboard…");
                    if paste.clicked() {
                        ui.ctx().data_mut(|data| data.remove::<f64>(hint_id));
                        self.clipboard_tasks.start_add_node_paste((self.add_node.lat.clone(), self.add_node.lon.clone()), ui.ctx());
                    }
                    if let Some(deadline) = ui.ctx().data_mut(|data| data.get_temp::<f64>(hint_id)) {
                        let remaining = deadline - ui.input(|input| input.time);
                        if remaining > 0.0 {
                            egui::Tooltip::for_widget(&paste).show(|ui| { ui.label("Use Paste and Parse to put the clipboard pair into both fields."); });
                            ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(remaining));
                        } else {
                            ui.ctx().data_mut(|data| data.remove::<f64>(hint_id));
                        }
                    }
                    if ui.button("Center at Coordinates")
                        .on_hover_text("Center the map at these coordinates without adding a node or changing the zoom. Accepts decimal degrees and degrees/minutes/seconds.")
                        .clicked()
                    {
                        match crate::app::ui::coordinates::parse_dialog_coordinates(&self.add_node.lat, &self.add_node.lon) {
                            Ok((lat, lon)) => self.apply_map_view(crate::app::ui::map_3d::MapViewCommand::Center {
                                position: walkers::Position::new(lon, lat),
                                zoom: None,
                            }),
                            Err(err) => self.error_dialog = Some(coordinate_error(&err)),
                        }
                    }
                });
                if let Some((lat, lon, _)) = &warnings
                    && (lat != &self.add_node.lat || lon != &self.add_node.lon) {
                    warnings = None;
                }
                if let Some((_, _, warning)) = &warnings {
                    let color = ui.visuals().warn_fg_color;
                    if warning.zero_latitude { ui.colored_label(color, "Warning: Latitude 0 is exactly on the equator. Did you mean to enter 0?"); }
                    if warning.zero_longitude { ui.colored_label(color, "Warning: Longitude 0 is exactly on the prime meridian. Did you mean to enter 0?"); }
                    if warning.distant { ui.colored_label(color, "Warning: This location is more than 500 km (about 311 miles) from every existing node. Check the coordinates."); }
                }
                if ui
                    .button(if warnings.is_some() { "Add Node Anyway" } else { "Add Node" })
                    .on_hover_text("Add and select a new node, then center the map with nearby geographic context")
                    .clicked()
                {
                    match crate::app::ui::coordinates::parse_dialog_coordinates(
                        &self.add_node.lat,
                        &self.add_node.lon,
                    ) {
                        Ok((lat, lon)) => {
                            let current = crate::app::ui::coordinates::coordinate_warnings(lat, lon, self.mesh.nodes().map(|node| (node.lat, node.lon)));
                            if current != crate::app::ui::coordinates::CoordinateWarnings::default()
                                && warnings.as_ref().is_none_or(|(_, _, previous)| *previous != current) {
                                warnings = Some((self.add_node.lat.clone(), self.add_node.lon.clone(), current));
                                return;
                            }
                            let Some(id) = self.allocate_node_id_for_edit() else { return };
                            let count = self.mesh.node_count() + 1;
                            let name = format!("Node {}", count);
                            let node = crate::graph::models::NodeProfile {
                                id,
                                name,
                                shortname: None,
                                lat,
                                lon,
                                coverage_range_m: None,
                                coverage_resolution_m: self.coverage_settings.hex_resolution_m,
                                coverage_angular_resolution_deg: self
                                    .coverage_settings.angular_resolution_deg,
                                ..Default::default()
                            };
                            add_node = Some(node);
                        }
                        Err(err) => {
                            self.error_dialog = Some(coordinate_error(&err));
                        }
                    }
                }
            });
        });
        ui.ctx().data_mut(|data| {
            if is_open && add_node.is_none() {
                if let Some(warnings) = warnings {
                    data.insert_temp(warning_id, warnings);
                } else {
                    data.remove::<(
                        String,
                        String,
                        crate::app::ui::coordinates::CoordinateWarnings,
                    )>(warning_id);
                }
            } else {
                data.remove::<(
                    String,
                    String,
                    crate::app::ui::coordinates::CoordinateWarnings,
                )>(warning_id);
                data.remove::<f64>(hint_id);
            }
        });
        if let Some(node) = add_node {
            let id = node.id;
            self.clipboard_tasks.cancel_add_node_paste();
            self.mesh.add_node(node.clone());
            self.focus_added_nodes(std::slice::from_ref(&node));
            self.push_command(NetworkCommand::NodeAdded(node));
            self.save_network();
            // Match Add Node Here: a new site's links are solved straight away.
            self.trigger_recalculation(ui.ctx(), Some(id));
            self.add_node.show_add_node_dialog = false;
            self.add_node.lat.clear();
            self.add_node.lon.clear();
        } else if !is_open {
            self.clipboard_tasks.cancel_add_node_paste();
            self.add_node.show_add_node_dialog = false;
            self.add_node.lat.clear();
            self.add_node.lon.clear();
        }
    }
}
