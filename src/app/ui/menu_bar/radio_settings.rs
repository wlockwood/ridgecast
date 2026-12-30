use super::*;

use crate::app::ui::{mhz_input, number_input, numeric_field};
use crate::coverage_bands::SignalBand;
use crate::engine::propagation::PropagationModel;

const NETWORK_FREQUENCY_MHZ: std::ops::RangeInclusive<f64> = 1.0..=6_000.0;

// Keep incomplete drags local so an edit starts only one new calculation.
fn commit_numeric_edit(
    ui: &mut egui::Ui,
    id: &str,
    value: &mut f64,
    show: impl FnOnce(&mut egui::Ui, &mut f64) -> egui::Response,
) -> bool {
    let id = ui.make_persistent_id(id);
    let frame = ui.ctx().cumulative_frame_nr();
    let draft = ui.data_mut(|data| {
        let draft = data.get_temp::<(u64, f64, f64)>(id);
        data.remove::<(u64, f64, f64)>(id);
        draft
    });
    let mut edited = draft
        .filter(|(at, old, _)| frame.saturating_sub(*at) <= 1 && *old == *value)
        .map_or(*value, |(_, _, input)| input);
    if show(ui, &mut edited).dragged() {
        ui.data_mut(|data| data.insert_temp(id, (frame, *value, edited)));
        return false;
    }
    let changed = *value != edited;
    *value = edited;
    changed
}

fn frequency_range_indicator(ui: &mut egui::Ui, mhz: f64, model: PropagationModel) {
    let (low, high) = match model {
        PropagationModel::ItmLongleyRice => (20.0_f64, 20_000.0_f64),
        PropagationModel::ItuRP1812 | PropagationModel::ItuRP1812Complete => (30.0, 6_000.0),
    };
    let inside = (low..=high).contains(&mhz);
    ui.label(format!(
        "{} supports {low:.0} MHz to {:.0} GHz",
        model.label(),
        high / 1_000.0,
    ));
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().min(360.0), 12.0),
        egui::Sense::hover(),
    );
    let x = |frequency: f64| {
        let fraction = ((frequency.clamp(low, high).log10() - low.log10())
            / (high.log10() - low.log10())) as f32;
        egui::lerp(rect.x_range(), fraction)
    };
    let y = rect.center().y;
    let track = egui::Stroke::new(1.0, ui.visuals().weak_text_color());
    ui.painter().hline(rect.x_range(), y, track);
    for tick in [low, 100.0, 1_000.0, 10_000.0, high] {
        if (low..=high).contains(&tick) {
            ui.painter().vline(x(tick), y - 3.0..=y + 3.0, track);
        }
    }
    let color = if inside {
        ui.visuals().text_color()
    } else {
        ui.visuals().warn_fg_color
    };
    if mhz.is_finite() {
        ui.painter()
            .vline(x(mhz), rect.y_range(), egui::Stroke::new(2.0, color));
    }
    if inside {
        ui.small("Within model range · logarithmic scale");
    } else {
        let message = match model {
            PropagationModel::ItuRP1812 if mhz.is_finite() => format!(
                "Requested {mhz:.3} MHz. The terrain diffraction model uses {:.3} MHz.",
                mhz.clamp(low, high),
            ),
            _ => format!(
                "{mhz:.3} MHz is outside this model's frequency range. Predicted loss is unavailable."
            ),
        };
        ui.colored_label(color, message);
    }
    if high > *NETWORK_FREQUENCY_MHZ.end() {
        ui.small("Network frequency entry is limited to 6 GHz.");
    }
}

fn fade_margin_scale(ui: &mut egui::Ui, marginal: f64, fair: f64, good: f64) {
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().min(360.0), 8.0),
        egui::Sense::hover(),
    );
    let x = |db: f64| egui::lerp(rect.x_range(), ((db + 30.0) / 70.0).clamp(0.0, 1.0) as f32);
    for (band, start, end) in [
        (SignalBand::Poor, -30.0, marginal),
        (SignalBand::Marginal, marginal, fair),
        (SignalBand::Fair, fair, good),
        (SignalBand::Good, good, 40.0),
    ] {
        if start < end {
            let (r, g, b) = band.rgb();
            ui.painter().rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(x(start), rect.top()),
                    egui::pos2(x(end), rect.bottom()),
                ),
                0.0,
                egui::Color32::from_rgb(r, g, b),
            );
        }
    }
    ui.small("−30 dB to +40 dB · Poor, Marginal, Fair, Good");
    if marginal == fair || fair == good {
        ui.small("Equal cutoffs merge the adjacent grades.");
    }
}

impl RidgeCastApp {
    /// The Fade Margin Settings window: link-visibility and SNR color-band thresholds. Edits write
    /// straight into the network config and are recorded as one undoable settings change.
    pub(crate) fn show_fade_margin_settings(&mut self, ui: &mut egui::Ui) {
        // Fade Margin Settings Dialog
        if self.radio_settings.show_fade_margin_window {
            crate::app::ui::interface_level::with_level(
                self.surface_level(crate::app::UiSurface::FadeMarginSettings),
                || {
                    let advanced = crate::app::ui::interface_level::shows(
                        crate::app::InterfaceLevel::Advanced,
                    );
                    let mut open = self.radio_settings.show_fade_margin_window;
                    let mut coverage_changed = false;
                    // These fields write straight into the network config, so the
                    // settings an undo has to restore are read before any of them run.
                    let settings_before = crate::app::NetworkSettings::capture(&self.mesh);
                    let mut settings_changed = false;
                    window_layout::fit_to_contents(
                egui::Window::new("Fade Margin Settings")
                    .open(&mut open)
                    .collapsible(false)
                    .default_width(440.0)
                    .resizable(true),
                ui.ctx(),
            )
            .show(ui.ctx(), |ui| {
                    window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::FadeMargin);
                    ui.label("Choose which links are visible and how coverage signal strength is colored. Fade margin is the predicted signal level above the effective noise floor, in decibels (dB); higher values mean more headroom.");
                    ui.add_space(5.0);

                    ui.add(
                        crate::app::ui::slider(&mut self.global_snr_threshold, -20.0..=50.0)
                            .step_by(1.0)
                            .text("Visible Link Threshold (dB)"),
                    )
                    .on_hover_text(
                        "Show links only when their predicted fade margin meets this value. Raise it to focus on stronger links; lower it to include weaker links. This does not change the coverage color thresholds below or any radio's transmit power.",
                    );
                    ui.add_space(5.0);
                    ui.separator();
                    ui.add_space(5.0);

                    if ui.checkbox(&mut self.mesh.config.smooth_coverage_colors, "Smooth coverage colors")
                        .on_hover_text("Blend fade-margin colors on the map and in exports. Turn off for distinct color bands. Coverage grades and counts stay the same.")
                        .changed()
                    {
                        coverage_changed = true;
                        settings_changed = true;
                    }
                    ui.add_space(5.0);

                    let config = &mut self.mesh.config;
                    let (marginal, fair, good) = (config.snr_color_marginal, config.snr_color_fair, config.snr_color_good);
                    // Match each cutoff's bounds to its neighbors. Coverage is refreshed after the edit.
                    let mut changed = false;
                    for (caption, value, bounds, tooltip) in [
                        ("Good", &mut config.snr_color_good, fair.min(40.0)..=40.0, "The minimum fade margin for Good coverage."),
                        ("Fair", &mut config.snr_color_fair, marginal.min(good)..=good, "The minimum fade margin for Fair coverage."),
                        ("Marginal", &mut config.snr_color_marginal, -30.0..=fair.max(-30.0), "The cutoff for Marginal coverage. Redundancy and Unique Coverage also use it to decide which sites serve a cell."),
                    ] {
                        changed |= commit_numeric_edit(ui, caption, value, |ui, value| {
                            numeric_field(ui, caption, number_input(value, bounds, 0.5, "dB"), tooltip)
                        });
                    }
                    settings_changed |= changed;
                    coverage_changed |= changed;
                    fade_margin_scale(ui, config.snr_color_marginal, config.snr_color_fair, config.snr_color_good);

                    if advanced {
                        ui.add_space(5.0);
                        ui.separator();
                        ui.add_space(5.0);
                        ui.label(egui::RichText::new("Best Unit").strong());
                        ui.add_space(5.0);

                        if commit_numeric_edit(ui, "best-unit-threshold", &mut self.mesh.config.best_unit_threshold, |ui, value| {
                            numeric_field(
                                ui,
                                "Best Unit Threshold",
                                number_input(value, -30.0..=40.0, 0.5, "dB"),
                                "Set the fade margin a site needs to qualify in Best Unit coverage. Raising it excludes weaker coverage.",
                            )
                        }) {
                            coverage_changed = true;
                            settings_changed = true;
                        }
                    }
                    });
                });
                    self.radio_settings.show_fade_margin_window = open;
                    if settings_changed {
                        let after = crate::app::NetworkSettings::capture(&self.mesh);
                        self.push_command(NetworkCommand::SettingsChanged {
                            before: settings_before,
                            after,
                        });
                    }
                    if coverage_changed {
                        self.save_network();
                        self.trigger_coverage_for_selection(ui.ctx(), false);
                    }
                },
            );
        }
    }

    /// The Network Frequency window. Changing the frequency invalidates every propagation result,
    /// so on release it saves the network and restarts both coverage and link calculation.
    pub(crate) fn show_network_frequency_settings(&mut self, ui: &mut egui::Ui) {
        if !self.can_edit_shared_catalog() {
            self.radio_settings.show_network_frequency_window = false;
            self.radio_settings.frequency_draft = None;
            return;
        }
        if self.radio_settings.show_network_frequency_window {
            let mut open = self.radio_settings.show_network_frequency_window;
            let mut frequency_changed = false;
            let epoch = self.network_document.epoch;
            let applied = self.mesh.frequency_mhz;
            let mut frequency = self
                .radio_settings
                .frequency_draft
                .take()
                .filter(|&(draft_epoch, baseline, _)| draft_epoch == epoch && baseline == applied)
                .map_or(applied, |(_, _, value)| value);
            window_layout::fit_to_contents(
                egui::Window::new("Network Frequency")
                    .default_width(480.0)
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false),
                ui.ctx(),
            )
            .show(ui.ctx(), |ui| {
                window_layout::scrolling_body(ui, |ui| {
                    ui.label(
                        "This frequency is used by network-wide link and coverage propagation calculations.",
                    );
                    let response = numeric_field(
                        ui,
                        "Frequency (MHz)",
                        mhz_input(&mut frequency).range(NETWORK_FREQUENCY_MHZ),
                        "Enter the operating frequency in MHz, for example 910.525.",
                    );
                    frequency_range_indicator(ui, frequency, self.radio_settings.propagation_settings.model);
                    if response.dragged() {
                        self.radio_settings.frequency_draft = Some((epoch, applied, frequency));
                    } else {
                        frequency_changed = response.drag_stopped() || response.changed();
                    }
                });
            });
            self.radio_settings.show_network_frequency_window = open;
            if !open {
                self.radio_settings.frequency_draft = None;
            }

            if frequency_changed && frequency != applied {
                let settings_before = crate::app::NetworkSettings::capture(&self.mesh);
                self.mesh.frequency_mhz = frequency;
                let after = crate::app::NetworkSettings::capture(&self.mesh);
                self.push_command(NetworkCommand::SettingsChanged {
                    before: settings_before,
                    after,
                });
                self.save_network();
                self.trigger_coverage_for_selection(ui.ctx(), false);
                self.trigger_recalculation(ui.ctx(), None);
            }
        } else {
            self.radio_settings.frequency_draft = None;
        }
    }

    /// Window for configuring network-wide ambient noise modeling parameters.
    ///
    /// Exposes controls for:
    /// - Enabling/disabling in-band traffic modeling on shared ISM/SRD allocations.
    /// - Setting per-band urban traffic congestion seeds (in dB above thermal kTB).
    /// - Setting adjacent-band receiver desensitization from out-of-band high-power transmitters.
    /// - Tuning population density weighting (WorldPop) vs satellite land cover (NLCD/Copernicus).
    ///
    /// Changes are tracked in undo history via `NetworkCommand::SettingsChanged`, persisted to the
    /// active network file, and invalidate cached coverage and site finder calculations.
    pub(crate) fn show_ambient_noise_settings(&mut self, ui: &mut egui::Ui) {
        if self.radio_settings.show_ambient_noise_window {
            let mut open = self.radio_settings.show_ambient_noise_window;
            let mut settings_changed = false;
            let settings_before = crate::app::NetworkSettings::capture(&self.mesh);

            window_layout::fit_to_contents(
                egui::Window::new("Ambient Noise Settings")
                    .open(&mut open)
                    .collapsible(false)
                    .default_width(540.0)
                    .min_width(440.0),
                ui.ctx(),
            )
            .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Noise);
                    ui.label(
                        "Tune environmental noise floor models, unlicensed in-band traffic seeds, and receiver desense.",
                    )
                    .on_hover_text(
                        "Environmental noise changes the modeled receiver noise floor and predicted signal margin. \
                         Adjust these assumptions to reflect conditions in your deployment area; the radio's required decoding SNR is separate.",
                    );
                    ui.add_space(5.0);

                    // 1. Shared band in-band traffic modeling enable checkbox
                    let mut occupancy_enabled =
                        self.mesh.config.ambient_noise.shared_band_occupancy_enabled;
                    if ui
                        .checkbox(
                            &mut occupancy_enabled,
                            "Model in-band traffic on shared/unlicensed bands",
                        )
                        .on_hover_text(
                            "Simulates aggregate channel activity from other unlicensed devices (e.g., LoRa nodes, \
                             weather stations, smart meters) sharing the band.\n\n\
                             • Enabled: Adds a noise floor penalty scaled by local urbanization and population density.\n\
                             • Disabled: Assumes an unoccupied channel with only ITU-R P.372 environmental noise and \
                               adjacent-band desensitization.",
                        )
                        .changed()
                    {
                        self.mesh.config.ambient_noise.shared_band_occupancy_enabled =
                            occupancy_enabled;
                        settings_changed = true;
                    }

                    ui.add_space(5.0);
                    ui.separator();
                    ui.add_space(5.0);

                    // 2. Per-band in-band traffic occupancy seeds
                    ui.label(
                        egui::RichText::new("In-Band Traffic Seeds (Occupancy Reference)").strong(),
                    )
                    .on_hover_text(
                        "Reference traffic congestion level (in dB above thermal kTB) encountered at maximum urban \
                         density (index = 1.0). In rural areas, the actual noise addition scales down toward zero.",
                    );
                    ui.small(
                        "Congestion headroom in dB above kTB at density index 1.0 (dense urban).",
                    );
                    ui.add_space(3.0);

                    for band in crate::engine::ambient_noise::SHARED_SPECTRUM_BANDS {
                        let band_label = band.label;
                        let default_val = band.occupancy_reference_db;
                        let mut current_val = self
                            .mesh
                            .config
                            .ambient_noise
                            .shared_band_occupancy_db
                            .get(band_label)
                            .copied()
                            .unwrap_or(default_val);

                        ui.horizontal(|ui| {
                            let label = format!("{band_label} ({:.1}–{:.1} MHz)", band.low_mhz, band.high_mhz);
                            if commit_numeric_edit(ui, band_label, &mut current_val, |ui, value| {
                                numeric_field(ui, &label, number_input(value, 0.0..=30.0, 0.5, "dB"), format!(
                                    "In-band traffic occupancy reference for {} ({:.1}–{:.1} MHz) in dB above thermal noise (kTB) \
                                     at dense urban density (index 1.0).\n\n\
                                     • Higher values: simulate heavier channel congestion, raising the noise floor and shrinking receiver coverage.\n\
                                     • Lower values: simulate quieter spectrum conditions.\n\
                                     • Default: {:.1} dB (a planning assumption, not a local measurement).\n\n\
                                     Tune this value against field spectrum analyzer or RSSI measurements if your local band is quieter or more congested.",
                                    band_label, band.low_mhz, band.high_mhz, default_val
                                ))
                            }) {
                                self.mesh
                                    .config
                                    .ambient_noise
                                    .shared_band_occupancy_db
                                    .insert(band_label.to_string(), current_val);
                                settings_changed = true;
                            }

                            let is_modified = (current_val - default_val).abs() > 0.01;
                            crate::app::ui::enabled_group(ui,is_modified,"This setting is already at its default. Reset becomes available after you change it.", |ui| {
                                if ui
                                    .button("Reset")
                                    .on_hover_text(format!(
                                        "Reset {} in-band occupancy reference back to the default {:.1} dB above kTB.",
                                        band_label, default_val
                                    ))
                                    .clicked()
                                {
                                    self.mesh
                                        .config
                                        .ambient_noise
                                        .shared_band_occupancy_db
                                        .insert(band_label.to_string(), default_val);
                                    settings_changed = true;
                                }
                            });
                        });
                    }

                    ui.add_space(5.0);
                    ui.separator();
                    ui.add_space(5.0);

                    // 3. Adjacent-band receiver desense
                    ui.label(egui::RichText::new("Adjacent-Band Receiver Desense").strong())
                        .on_hover_text(
                            "Models receiver front-end selectivity degradation when operating near strong licensed transmitters (e.g., cellular base stations).",
                        );
                    let default_desense =
                        crate::engine::ambient_noise::AmbientNoiseConfig::default().adjacent_band_desense_db;
                    let mut desense = self.mesh.config.ambient_noise.adjacent_band_desense_db;
                    ui.horizontal(|ui| {
                        if commit_numeric_edit(ui, "desense", &mut desense, |ui, value| {
                            numeric_field(
                                ui,
                                "Receiver desense",
                                number_input(value, 0.0..=20.0, 0.5, "dB"),
                                "Receiver front-end desensitization in dB at dense urban density (index 1.0) caused by \
                                 strong out-of-band licensed transmitters (e.g., cellular LTE/5G base stations near 900 MHz \
                                 or GSM near 868 MHz).\n\n\
                                 • 0.0 dB: Assumes ideal cavity bandpass filtering, high dynamic range front-ends, or remote \
                                   rural sites far from cellular towers.\n\
                                 • 6.0 dB (Default): A planning assumption at full density; actual receiver filtering and local signals can differ.\n\
                                 • 10.0–20.0 dB: Harsh RF environments with co-located cellular antennas or broadband commercial transmitters.",
                            )
                        }) {
                            self.mesh.config.ambient_noise.adjacent_band_desense_db = desense;
                            settings_changed = true;
                        }

                        let is_modified = (desense - default_desense).abs() > 0.01;
                        crate::app::ui::enabled_group(ui,is_modified,"This setting is already at its default. Reset becomes available after you change it.", |ui| {
                            if ui
                                .button("Reset")
                                .on_hover_text(format!(
                                    "Reset adjacent-band receiver desensitization back to the default {:.1} dB.",
                                    default_desense
                                ))
                                .clicked()
                            {
                                self.mesh.config.ambient_noise.adjacent_band_desense_db =
                                    default_desense;
                                settings_changed = true;
                            }
                        });
                    });

                    ui.add_space(5.0);
                    ui.separator();
                    ui.add_space(5.0);

                    // 4. Density Index & Population Blending
                    egui::CollapsingHeader::new("Advanced Density & Population Blending")
                        .id_salt("ambient_noise_density_blending")
                        .show(ui, |ui| {
                            let mut population_percent = 100.0 * self.mesh.config.ambient_noise.population_blend;
                            let default_pop_blend =
                                crate::engine::ambient_noise::AmbientNoiseConfig::default().population_blend;
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Land cover");
                                if commit_numeric_edit(ui, "population-weight", &mut population_percent, |ui, value| {
                                    ui.add(crate::app::ui::slider(value, 0.0..=100.0)
                                        .suffix("%")
                                        .step_by(1.0)
                                        .custom_parser(crate::app::ui::parse_percent)
                                        .text("Population weight"))
                                        .on_hover_text("Blend the WorldPop population layer with satellite land cover. At 0% use land cover, at 100% use population. The default is 20% population. The available layer is used by itself when only one has data.")
                                }) {
                                    self.mesh.config.ambient_noise.population_blend = population_percent / 100.0;
                                    settings_changed = true;
                                }
                                ui.label("Population");
                                let is_modified = (population_percent / 100.0 - default_pop_blend).abs() > 0.01;
                                crate::app::ui::enabled_group(ui,is_modified,"This setting is already at its default. Reset becomes available after you change it.", |ui| {
                                    if ui
                                        .button("Reset")
                                        .on_hover_text(format!(
                                            "Reset population blend weight to the default {:.2} (20% population, 80% land cover).",
                                            default_pop_blend
                                        ))
                                        .clicked()
                                    {
                                        self.mesh.config.ambient_noise.population_blend =
                                            default_pop_blend;
                                        settings_changed = true;
                                    }
                                });
                            });

                            let mut ref_density =
                                self.mesh.config.ambient_noise.population_reference_density;
                            let default_ref_density = crate::engine::ambient_noise::AmbientNoiseConfig::default()
                                .population_reference_density;
                            ui.horizontal(|ui| {
                                if commit_numeric_edit(ui, "reference-density", &mut ref_density, |ui, value| self.unit_system.density_input(
                                    ui,
                                    value,
                                    500.0..=10_000.0,
                                    format!(
                                        "Human population density that maps to a 1.0 source density index (maximum urban congestion):\n\n• Lower values (e.g. {}): moderately dense suburbs quickly reach peak urban noise levels.\n• {} (default): suburban areas scale smoothly, with only city cores reaching full saturation.\n• Higher values (e.g. {}): dense metropolitan areas are needed to reach peak ambient noise.",
                                        self.unit_system.density(1_000.0),
                                        self.unit_system.density(default_ref_density),
                                        self.unit_system.density(6_000.0),
                                    ),
                                )) {
                                    self.mesh
                                        .config
                                        .ambient_noise
                                        .population_reference_density = ref_density;
                                    settings_changed = true;
                                }
                                let is_modified = (ref_density - default_ref_density).abs() > 1.0;
                                crate::app::ui::enabled_group(ui,is_modified,"This setting is already at its default. Reset becomes available after you change it.", |ui| {
                                    if ui
                                        .button("Reset")
                                        .on_hover_text(format!(
                                            "Reset reference population density back to the default {}.",
                                            self.unit_system.density(default_ref_density)
                                        ))
                                        .clicked()
                                    {
                                        self.mesh
                                            .config
                                            .ambient_noise
                                            .population_reference_density = default_ref_density;
                                        settings_changed = true;
                                    }
                                });
                            });
                        })
                        .header_response
                        .on_hover_text(
                            "Fine-tune how WorldPop human population density and satellite land cover rasters combine \
                             to compute the local 0.0–1.0 urbanization density index.",
                        );

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(5.0);

                    settings_changed |= crate::app::ui::rf_settings::atmospheric_settings_ui(ui, &mut self.mesh.config.ambient_noise.atmospheric);

                    // 5. Reset All to Defaults button
                    let is_customized = self.mesh.config.ambient_noise
                        != crate::engine::ambient_noise::AmbientNoiseConfig::default();
                    ui.horizontal(|ui| {
                        crate::app::ui::enabled_group(ui,is_customized,"This setting is already at its default. Reset becomes available after you change it.", |ui| {
                            if ui
                                .button("Reset All to Defaults")
                                .on_hover_text(
                                    "Restore all ambient noise parameters (traffic seeds, receiver desensitization, and population blending) \
                                     back to their standard factory defaults.",
                                )
                                .clicked()
                            {
                                self.mesh.config.ambient_noise =
                                    crate::engine::ambient_noise::AmbientNoiseConfig::default();
                                settings_changed = true;
                            }
                        });
                    });
                }));
            self.radio_settings.show_ambient_noise_window = open;

            if settings_changed {
                let after = crate::app::NetworkSettings::capture(&self.mesh);
                self.push_command(NetworkCommand::SettingsChanged {
                    before: settings_before,
                    after,
                });
                self.save_network();
                // Noise floors feed every SNR, so anything derived from them is dropped and
                // links and coverage are recomputed from scratch.
                let old = std::mem::take(&mut self.link_run.ambient_noise_results);
                rayon::spawn(move || drop(old));
                self.invalidate_site_rankings();
                self.site_scan.suppression_work.cancel();
                self.site_scan.results = std::sync::Arc::new(Default::default());
                self.site_scan.overlay_results = std::sync::Arc::new(Default::default());
                self.coverage_display.cache = std::sync::Arc::new(Vec::new());
                self.trigger_recalculation(ui.ctx(), None);
                self.trigger_coverage_for_selection(ui.ctx(), false);
            }
        }
    }
}
