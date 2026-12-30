use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use crate::graph::models::{DirectedLink, NodeId, ResolvedNodeProfile};
use eframe::egui;

impl RidgeCastApp {
    /// Show the stored directed result in 3D or the existing link budget in 2D.
    /// Additional 2D terrain details come from a background worker.
    pub fn show_selected_link_window(&mut self, ui: &mut egui::Ui) {
        if self.map_3d.active() {
            if let Some((source, target)) = self.link_inspection.selected_link {
                self.show_stored_directed_link_window(ui, source, target);
            }
            return;
        }
        crate::app::ui::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::MapViewport),
            || {
                if let Some((src_id, dst_id)) = self.link_inspection.selected_link {
                    self.request_selected_link_details(src_id, dst_id);
                    let mut is_open = true;
                    let ctx = ui.ctx().clone();
                    let src_name = self
                        .mesh
                        .get_node(src_id)
                        .map(|n| n.name.clone())
                        .unwrap_or_else(|| src_id.to_string());
                    let dst_name = self
                        .mesh
                        .get_node(dst_id)
                        .map(|n| n.name.clone())
                        .unwrap_or_else(|| dst_id.to_string());
                    window_layout::fit_to_contents(
                        egui::Window::new(format!("Link Details: {} <-> {}", src_name, dst_name))
                            .id(egui::Id::new("link_details"))
                            .open(&mut is_open)
                            .default_width(460.0)
                            .min_width(360.0),
                        &ctx,
                    )
                    .show(&ctx, |ui| {
                        window_layout::scrolling_body(ui, |ui| {
                            if let (Some(src), Some(dst)) = (
                                self.mesh.resolve_node(src_id),
                                self.mesh.resolve_node(dst_id),
                            ) {
                                let Some(mhz)=src.radio.pair_mhz(dst.radio,self.mesh.frequency_mhz) else {ui.label("No common off-site channel.");return;};
                                let distance_m = crate::engine::terrain::haversine_distance_m(
                                    src.lat, src.lon, dst.lat, dst.lon,
                                );
                                // Free-space path loss in dB for km and MHz: 20log10(d) + 20log10(f) + 32.44.
                                let fspl = 20.0 * (distance_m / 1000.0).log10()
                                    + 20.0 * mhz.log10()
                                    + 32.44;
                                ui.label(format!(
                                    "Distance: {}",
                                    self.unit_system.distance(distance_m)
                                ));
                                ui.label(format!("Free Space Path Loss: {:.1} dB", fspl));

                                if let Some(details) = self
                                    .link_inspection
                                    .selected_link_details
                                    .as_ref()
                                    .filter(|details| {
                                        details.source_id == src_id && details.target_id == dst_id
                                    })
                                {
                                    ui.label(format!(
                                        "Terrain Source: {}",
                                        details.terrain_source_summary
                                    ));
                                    if self.land_cover_config.enabled {
                                        ui.label(format!(
                                            "Land Cover Loss: {:.1} dB",
                                            details.land_cover_loss_db
                                        ));
                                    } else if crate::app::ui::interface_level::shows(
                                        crate::app::InterfaceLevel::Advanced,
                                    ) {
                                        ui.label("Land Cover Loss: Disabled (Enable in Settings)");
                                    } else {
                                        ui.label("Land Cover Loss: Disabled");
                                    }
                                } else {
                                    ui.horizontal(|ui| {
                                        ui.spinner();
                                        ui.label("Evaluating terrain and land cover...");
                                    });
                                }

                                ui.separator();

                                let tx_bearing = crate::graph::models::bearing_deg(
                                    src.lat, src.lon, dst.lat, dst.lon,
                                );
                                let rx_bearing = crate::graph::models::bearing_deg(
                                    dst.lat, dst.lon, src.lat, src.lon,
                                );
                                let tx_power = src.tx_power_dbm;
                                let ray_elevation = self
                                    .link_inspection
                                    .selected_link_details
                                    .as_ref()
                                    .filter(|details| {
                                        details.source_id == src_id && details.target_id == dst_id
                                    })
                                    .map(|details| details.geometric_ray_elevation_deg)
                                    .unwrap_or(0.0);
                                let tx_gain = src.gain_for_ray_dbi(tx_bearing, ray_elevation);
                                let sys_loss = src.system_loss_db;
                                let rx_sens = dst.rx_sensitivity_dbm;
                                let rx_gain = dst.gain_for_ray_dbi(rx_bearing, -ray_elevation);

                                // Show the off-boresight penalty so a directional
                                // antenna that is aimed elsewhere is obvious here.
                                let gain_note = |profile: &ResolvedNodeProfile, bearing: f64| {
                                    if profile.antenna_directional {
                                        format!(
                                            " ({:.1} dBi boresight at {:.0}°, path bearing {:.0}°)",
                                            profile.antenna_gain_dbi,
                                            profile.antenna_azimuth_deg,
                                            bearing
                                        )
                                    } else {
                                        String::new()
                                    }
                                };

                                ui.label(format!("TX Power: {:.1} dBm", tx_power));
                                ui.label(format!(
                                    "TX Gain: {:.1} dBi{}",
                                    tx_gain,
                                    gain_note(&src, tx_bearing)
                                ));
                                ui.label(format!("System Loss: {:.1} dB", sys_loss));
                                ui.label(format!(
                                    "RX Gain: {:.1} dBi{}",
                                    rx_gain,
                                    gain_note(&dst, rx_bearing)
                                ));
                                ui.label(format!("RX Sensitivity: {:.1} dBm", rx_sens));

                                ui.separator();
                                ui.label(format!("RX system loss · {:.1} dB", dst.system_loss_db));
                                if let Some(offset) = src.calibration {
                                    ui.label(format!("Drive-test correction · {:+.2} dB", offset.value()))
                                        .on_hover_text("Prediction offset for the transmitting system. Physical EIRP is unchanged.");
                                }
                                // Use the same directed result as the map. Its reference can be
                                // either sensitivity or noise and includes both system losses.
                                if let Some(link) = self.mesh.directed_link(src_id, dst_id) {
                                    ui.label(format!("Total Path Loss: {:.1} dB", link.path_loss_db));
                                    ui.label(format!("Excess over free space · {:.1} dB", link.path_loss_db - fspl));
                                    ui.label(format!("Received Power: {:.1} dBm", link.rsl_dbm));
                                    ui.label(format!("Receiver reference · {:.1} dBm", link.rsl_dbm - link.snr_db));
                                    ui.label(format!("Fade Margin: {:.1} dB", link.snr_db));
                                } else {
                                    ui.label("Link not viable or uncalculated.");
                                }
                                self.profile.ui.weather.show(ui,crate::app::ui::link_profile::weather::Link{
                                    endpoints:[(src.lat,src.lon),(dst.lat,dst.lon)],
                                    mhz,
                                    margin:self.mesh.directed_link(src_id,dst_id).map(|l|l.snr_db),
                                    elevation:self.link_inspection.selected_link_details.as_ref()
                                        .filter(|d|d.source_id==src_id && d.target_id==dst_id)
                                        .map(|d|d.geometric_ray_elevation_deg),
                                }, self.experimental_enabled());
                            }
                        })
                    });
                    if !is_open {
                        self.close_selected_link_window();
                    }
                }
            },
        );
    }

    fn show_stored_directed_link_window(
        &mut self,
        ui: &mut egui::Ui,
        source: NodeId,
        target: NodeId,
    ) {
        let experimental = self.experimental_enabled();
        let Some((src, dst)) = self.mesh.get_node(source).zip(self.mesh.get_node(target)) else {
            self.close_selected_link_window();
            return;
        };
        let mut is_open = true;
        let Some(mhz) = src.radio.pair_mhz(dst.radio, self.mesh.frequency_mhz) else {
            self.close_selected_link_window();
            return;
        };
        let mut show_profile = false;
        window_layout::fit_to_contents(
            egui::Window::new("Directed Link")
                .id(egui::Id::new("link_details"))
                .open(&mut is_open)
                .default_width(350.0),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.heading(format!("{} → {}", src.active_name(), dst.active_name()));
                if let Some(link) = self.mesh.directed_link(source, target) {
                    ui.weak("Stored RF result");
                    egui::Grid::new("directed_link_budget")
                        .num_columns(2)
                        .show(ui, |ui| {
                            for (label, value, help) in stored_rf_rows(link) {
                                ui.label(label).on_hover_text(help);
                                ui.strong(value).on_hover_text(help);
                                ui.end_row();
                            }
                        });
                    ui.label(link.provenance.badge());
                } else {
                    ui.label("No stored RF result for this direction.");
                }
                self.profile.ui.weather.show(ui,crate::app::ui::link_profile::weather::Link{
                    endpoints:[(src.lat,src.lon),(dst.lat,dst.lon)],
                    mhz,
                    margin:self.mesh.directed_link(source,target).map(|l|l.snr_db),
                    elevation:None,
                }, experimental);
                if self.map_3d.scene_has_missing_terrain() {
                    ui.weak("Hatched ground marks gaps in terrain evidence, so use Link Profile to assess clearance.");
                }
                show_profile = ui
                    .button("Show Link Profile")
                    .on_hover_text("Open this direction in Link Profile to inspect clearance, data sources and mounting-height options.")
                    .clicked();
            });
        });
        if show_profile {
            crate::app::actions::select_link_profile(
                &mut self.link_inspection.evaluate_link,
                source,
                target,
            );
        }
        if !is_open {
            self.close_selected_link_window();
        }
    }

    fn close_selected_link_window(&mut self) {
        self.link_inspection.selected_link = None;
        self.link_inspection.selected_link_eval = None;
        self.link_inspection.selected_link_details = None;
        self.link_inspection.selected_link_details_pending = None;
        self.link_inspection.selected_link_details_rx = None;
    }
}

fn stored_rf_rows(link: &DirectedLink) -> [(&'static str, String, &'static str); 5] {
    let level = |value: f64, unit| {
        if value.is_finite() {
            format!("{value:.1} {unit}")
        } else {
            "Unavailable".into()
        }
    };
    let noise_floor = link
        .receiver_noise
        .filter(|noise| noise.effective_noise_floor_dbm.is_finite())
        .map_or_else(
            || "Unavailable".into(),
            |noise| {
                format!(
                    "{:.1} dBm ({})",
                    noise.effective_noise_floor_dbm,
                    noise.source.label(),
                )
            },
        );
    [
        (
            "Fade margin",
            level(link.snr_db, "dB"),
            "Stored margin above the receive reference used to solve this direction.",
        ),
        (
            "Received power",
            level(link.rsl_dbm, "dBm"),
            "Received signal level recorded in this link result.",
        ),
        (
            "Path loss",
            level(link.path_loss_db, "dB"),
            "Stored signal loss along this propagation path.",
        ),
        (
            "Receiver reference",
            level(link.rsl_dbm - link.snr_db, "dBm"),
            "The solve may use a noise floor or a sensitivity reference. This value is the difference between its stored received power and margin.",
        ),
        (
            "Effective noise floor",
            noise_floor,
            "Noise floor and source retained with this result. Some stored links have no noise-floor record.",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ambient_noise::{NoiseFloorSelection, NoiseFloorSource};

    #[test]
    fn directed_budget_uses_only_values_retained_with_the_link() {
        let mut link = DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 123.4,
            rsl_dbm: -103.5,
            snr_db: 8.5,
            receiver_noise: Some(NoiseFloorSelection {
                modeled_noise_floor_dbm: -116.0,
                effective_noise_floor_dbm: -112.0,
                source: NoiseFloorSource::MeasuredOverride,
            }),
            provenance: Default::default(),
        };
        let rows = stored_rf_rows(&link).map(|(_, value, _)| value);
        assert_eq!(
            rows,
            [
                "8.5 dB",
                "-103.5 dBm",
                "123.4 dB",
                "-112.0 dBm",
                "-112.0 dBm (measured override)"
            ]
        );

        link.receiver_noise = None;
        let rows = stored_rf_rows(&link);
        assert_eq!(rows[3].1, "-112.0 dBm");
        assert_eq!(rows[4].1, "Unavailable");
    }
}
