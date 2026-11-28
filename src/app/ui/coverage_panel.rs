//! Coverage calculation workbench and population results.

use eframe::egui;

use crate::app::coverage_workspace::{CoverageSelection, coverage_radio_is_eligible};
use crate::app::units::{UnitSystem, height_slider};
use crate::app::{CoverageAlgorithm, CoverageMergeMode, CoverageMode, RidgeCastApp};
use crate::coverage_workspace::default_coverage_test_node;
use crate::graph::models::NodeProfile;

/// Whether a coverage run would solve this node: it must be enabled, visible and not a marker,
/// and either selected or, in Unique Coverage with exactly one node selected, any eligible node
/// (the others are the comparison set the one selected radio is measured against).
fn coverage_node_is_evaluated(
    node: &crate::graph::models::NodeProfile,
    selection: &std::collections::HashSet<crate::graph::models::NodeId>,
    merge_mode: CoverageMergeMode,
) -> bool {
    coverage_radio_is_eligible(node)
        && (selection.contains(&node.id)
            || (merge_mode == CoverageMergeMode::UniqueCoverage && selection.len() == 1))
}

/// Rounds a population estimate to whole people and groups it in thousands.
/// Negative inputs are not expected and are rendered as-is rather than being
/// grouped, which would put a separator directly after the sign.
fn grouped_thousands(value: f64) -> String {
    let rounded = value.round() as i64;
    if rounded < 0 {
        return rounded.to_string();
    }
    let digits = rounded.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.char_indices() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Width of the band-name column, sized to the longest name ("Marginal").
const BAND_LABEL_WIDTH: usize = 8;
/// Width of the percentage column, sized to "100%".
const BAND_SHARE_WIDTH: usize = 4;

/// One row of the signal-strength readout: `Good      66% -  66,000`.
///
/// Every field has a fixed character width so the columns land in the same
/// place on every row and after every recalculation. That only translates into
/// fixed pixel positions in a monospace font, so callers must render the result
/// as one.
fn signal_band_row(label: &str, share: Option<f64>, count: &str, count_width: usize) -> String {
    let share = match share {
        Some(pct) => format!(
            "{:>width$}%",
            pct.round() as i64,
            width = BAND_SHARE_WIDTH - 1
        ),
        // No population data to divide by. A literal 0% would read as "nobody
        // lives here" rather than "we do not know yet".
        None => format!("{:>width$}%", "?", width = BAND_SHARE_WIDTH - 1),
    };
    format!(
        "{label:<label_width$} {share} - {count:>count_width$}",
        label_width = BAND_LABEL_WIDTH
    )
}

/// The denominator line under the bands. Blanks the percentage column so the
/// count still lands in the same column as the rows above it.
fn free_space_row(count: &str, count_width: usize) -> String {
    format!(
        "{:<label_width$} {:>share_width$}   {count:>count_width$}",
        "Ideal",
        "",
        label_width = BAND_LABEL_WIDTH,
        share_width = BAND_SHARE_WIDTH
    )
}

/// Body of the signal-strength readout: one row per band, then the free-space
/// denominator they are reported against.
///
/// Split out from the panel so it can be rendered — and its layout checked —
/// without standing up the whole application.
fn show_population_bands(ui: &mut egui::Ui, pop: crate::app::CoveragePopulation) {
    let bands = [
        ("Good", pop.good),
        ("Fair", pop.fair),
        ("Marginal", pop.marginal),
        ("Poor", pop.poor),
    ];
    let counts: Vec<String> = bands
        .iter()
        .enumerate()
        .map(|(index, (_, value))| {
            if pop.band_sampled[index] == 0 && pop.band_missing[index] > 0 {
                "Unavailable".to_string()
            } else {
                grouped_thousands(*value)
            }
        })
        .collect();
    let ideal = if pop.free_space_sampled == 0 && pop.free_space_missing > 0 {
        "Unavailable".to_string()
    } else {
        grouped_thousands(pop.free_space)
    };
    // The widest number sets the column for all of them. The denominator shares
    // that column and, being a superset of the bands, is usually the widest.
    let count_width = counts
        .iter()
        .chain(std::iter::once(&ideal))
        .map(|c| c.len())
        .max()
        .unwrap_or(0);

    for ((name, value), count) in bands.iter().zip(&counts) {
        ui.label(
            egui::RichText::new(signal_band_row(
                name,
                pop.share_of_free_space(*value),
                count,
                count_width,
            ))
            .monospace(),
        );
    }
    ui.separator();
    ui.label(egui::RichText::new(free_space_row(&ideal, count_width)).monospace())
        .on_hover_text(
            "Everyone the same nodes would reach on free-space path loss alone — no \
             terrain, no land cover — out to each node's configured coverage range. \
             Each band's percentage is its share of this number.",
        );
    if pop.free_space_sampled > 0 && pop.free_space_missing > 0 {
        ui.small("Partial free-space estimate. Some cells lack population data.");
    }
}

fn show_test_radio(
    ui: &mut egui::Ui,
    test_node: &mut NodeProfile,
    units: UnitSystem,
    force_open: bool,
) -> bool {
    ui.strong("Test radio at each map cell")
        .on_hover_text("The hypothetical radio evaluated at each cell for coverage.");
    let editor = egui::CollapsingHeader::new("Edit test radio")
        .open(force_open.then_some(true))
        .show(ui, |ui| {
            ui.small(
                "These settings apply only to the test radio at each map cell. \
                 It receives in TX coverage and transmits in RX coverage. \
                 The defaults model a pocket node at waist height.",
            );

            let mut radio = test_node.resolve(None);
            let mut changed = false;
            let response = ui
                .add(
                    super::slider(&mut radio.tx_power_dbm, 0.0..=50.0)
                        .step_by(1.0)
                        .text("TX Power (dBm)"),
                )
                .on_hover_text("Transmit power of the test radio in dBm. In RX coverage, higher power can let the test radio reach selected sites from farther away.");
            if response.changed() {
                test_node.tx_power_dbm = Some(radio.tx_power_dbm);
            }
            changed |= response.drag_stopped() || (response.changed() && !response.dragged());

            let response = ui
                .add(
                    super::slider(&mut radio.rx_sensitivity_dbm, -120.0..=-50.0)
                        .step_by(1.0)
                        .text("RX Sensitivity (dBm)"),
                )
                .on_hover_text("Weakest signal in dBm the test radio can still decode. It acts as the receiver in TX coverage; a more negative value (more sensitive) widens coverage.");
            if response.changed() {
                test_node.rx_sensitivity_dbm = Some(radio.rx_sensitivity_dbm);
            }
            changed |= response.drag_stopped() || (response.changed() && !response.dragged());

            let response = ui
                .add(
                    super::slider(&mut radio.antenna_gain_dbi, 0.0..=30.0)
                        .step_by(0.5)
                        .text("Antenna Gain (dBi)"),
                )
                .on_hover_text("Antenna gain of the test radio in dBi, applied when it transmits and when it receives. A small handheld or whip antenna is typically 0–3 dBi.");
            if response.changed() {
                test_node.antenna_gain_dbi = Some(radio.antenna_gain_dbi);
            }
            changed |= response.drag_stopped() || (response.changed() && !response.dragged());

            let response = height_slider(
                ui,
                units,
                &mut radio.antenna_height_agl,
                0.0..=100.0,
                "Antenna Height",
                1.0,
                "Antenna height above ground level (AGL) of the test radio.",
            );
            if response.changed() {
                test_node.antenna_height_agl = Some(radio.antenna_height_agl);
            }
            changed |= response.drag_stopped() || (response.changed() && !response.dragged());

            let response = ui
                .add(super::slider(&mut radio.system_loss_db, 0.0..=30.0).text("System loss (dB)"))
                .on_hover_text("Feedline and other system losses of the test radio.");
            if response.changed() {
                test_node.system_loss_db = Some(radio.system_loss_db);
            }
            changed |= response.drag_stopped() || (response.changed() && !response.dragged());

            if ui
                .button("Reset to defaults")
                .on_hover_text("Restore the waist-height pocket-node settings for the test radio.")
                .clicked()
            {
                let defaults = default_coverage_test_node();
                changed |= *test_node != defaults;
                *test_node = defaults;
            }
            changed
        });
    if editor.fully_closed() {
        let radio = test_node.resolve(None);
        ui.small(format!(
            "TX {:.0} dBm · RX {:.0} dBm · Gain {:.1} dBi",
            radio.tx_power_dbm, radio.rx_sensitivity_dbm, radio.antenna_gain_dbi
        ));
        ui.small(format!(
            "Height {} AGL · Loss {:.1} dB",
            units.height(radio.antenna_height_agl),
            radio.system_loss_db
        ));
    }
    editor
        .header_response
        .on_hover_text("Expand to edit the test radio. Collapse to show its current settings.");
    editor.body_returned.unwrap_or_default()
}

impl RidgeCastApp {
    /// Draws the Coverage side panel on the UI thread. Edits to the test radio, resolution,
    /// radius or question save the network and retrigger coverage for the selection, but only
    /// once a slider is released, so dragging never starts a run per frame. A question the
    /// selection no longer supports silently falls back to Max Fade Margin.
    pub(crate) fn show_coverage_workbench(&mut self, ui: &mut egui::Ui) {
        super::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::CoveragePanel),
            || {
                let advanced = super::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                let selection = self.coverage_selection();
                let ham_locations = selection.amateur_locations;
                let total_selected = selection.radios + ham_locations;
                let mut coverage_changed = false;
                ui.horizontal(|ui| {
                    ui.heading("Coverage");
                    super::tool_guides::panel_toggle_button(
                        ui,
                        super::tool_guides::ToolGuide::Coverage,
                    );
                });
                ui.label(format!("Current selection · {total_selected} eligible sites"))
                    .on_hover_text("Counts enabled, visible radio sites and selected amateur-license locations. Hidden, disabled, and marker nodes do not count.");
                if total_selected == 0 {
                    ui.weak("Select radio sites in Network or on the map.");
                }
                if !advanced {
                    ui.small("Changing the selected sites or their radio settings recalculates coverage.");
                }
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .radio_value(&mut self.coverage_mode, CoverageMode::TxCoverage, "TX")
                        .on_hover_text("Show where the selected nodes can transmit a usable signal.")
                        .changed()
                    {
                        coverage_changed = true;
                    }
                    if ui
                        .radio_value(&mut self.coverage_mode, CoverageMode::RxCoverage, "RX")
                        .on_hover_text("Show where the selected nodes can receive a usable signal.")
                        .changed()
                    {
                        coverage_changed = true;
                    }
                    if ui.radio_value(&mut self.coverage_mode, CoverageMode::TwoWayCoverage, "Two-way")
                        .on_hover_text(if advanced {
                            "Require usable TX and RX from the same serving site. Combine each site's exact directional margins before choosing an owner; asymmetric radios and unavailable directions remain explicit. Uses CPU."
                        } else {
                            "Show where the same site can send and receive a usable signal."
                        })
                        .changed() {
                        coverage_changed = true;
                    }
                });

                ui.small(match self.coverage_mode {
                    CoverageMode::TxCoverage => "Site transmits to the test radio",
                    CoverageMode::RxCoverage => "Test radio transmits to the site",
                    CoverageMode::TwoWayCoverage => {
                        "The test radio and the same site must reach each other"
                    }
                });
                ui.separator();
                if !advanced {
                    let radio = self.test_node.resolve(None);
                    let radio_kind = if self.test_node == default_coverage_test_node() {
                        "Default"
                    } else {
                        "Custom"
                    };
                    egui::CollapsingHeader::new(format!("{radio_kind} test radio"))
                        .show(ui, |ui| {
                            ui.small(crate::app::coverage_workspace::coverage_test_radio_summary(
                                &radio,
                                self.coverage_mode,
                                &self.unit_system.height(radio.antenna_height_agl),
                            ));
                            ui.small("Open Coverage in Advanced mode to edit these settings.");
                            if ui
                                .button("Switch to Advanced")
                                .on_hover_text(
                                    "Switch RidgeCast to Advanced mode to edit the test radio.",
                                )
                                .clicked()
                            {
                                self.set_interface_mode(
                                    crate::app::InterfaceMode::Advanced,
                                    ui.ctx(),
                                );
                            }
                        })
                        .header_response
                        .on_hover_text(
                            "Inspect the effective radio that is modeled in each map cell.",
                        );
                }
                if advanced {
                    let mut is_flashing = false;
                    let mut alpha = 0.0;
                    if let Some(until) = self.flash_test_node_until {
                        let now = std::time::Instant::now();
                        if now < until {
                            is_flashing = true;
                            ui.ctx().request_repaint();
                            let remaining = until.duration_since(now).as_secs_f32();
                            alpha = (remaining * 10.0).sin().abs() * 0.5;
                        } else {
                            self.flash_test_node_until = None;
                        }
                    }

                    let frame = if is_flashing {
                        egui::Frame::NONE
                            .fill(egui::Color32::from_rgba_unmultiplied(
                                255,
                                255,
                                0,
                                (alpha * 255.0) as u8,
                            ))
                            .inner_margin(4.0)
                    } else {
                        egui::Frame::NONE
                    };

                    coverage_changed |= frame
                        .show(ui, |ui| {
                            show_test_radio(ui, &mut self.test_node, self.unit_system, is_flashing)
                        })
                        .inner;
                }
                coverage_changed |= show_coverage_comparisons(
                    ui,
                    &selection,
                    advanced,
                    &mut self.coverage_merge_mode,
                );

                ui.horizontal_wrapped(|ui| {
                    ui.label("Presets").on_hover_text(if advanced {
                        "Quickly configure coverage resolution and angular step for common workflows."
                    } else {
                        "Choose how much map detail to calculate. Finer detail usually takes longer."
                    });
                    if ui.selectable_label(self.coverage_hex_resolution_m == 200.0 && self.coverage_angular_resolution_deg == 5.0, "⚡ Draft")
                        .on_hover_text(if advanced {
                            "Quick exploration with a 200 m hex radius and a 5.0° angular step for Radial Sweep."
                        } else {
                            "Use a coarse grid for a quick preview."
                        })
                        .clicked()
                    {
                        self.coverage_hex_resolution_m = 200.0;
                        self.mesh.config.coverage_hex_resolution_m = 200.0;
                        self.coverage_angular_resolution_deg = 5.0;
                        coverage_changed = true;
                    }
                    if ui.selectable_label(self.coverage_hex_resolution_m == 50.0 && self.coverage_angular_resolution_deg == 1.0, "🎯 Planning")
                        .on_hover_text(if advanced {
                            "General planning with a 50 m hex radius and a 1.0° angular step for Radial Sweep."
                        } else {
                            "Balance map detail and calculation time for everyday planning."
                        })
                        .clicked()
                    {
                        self.coverage_hex_resolution_m = 50.0;
                        self.mesh.config.coverage_hex_resolution_m = 50.0;
                        self.coverage_angular_resolution_deg = 1.0;
                        coverage_changed = true;
                    }
                    if ui.selectable_label(self.coverage_hex_resolution_m == 15.0 && self.coverage_angular_resolution_deg == 0.5, "🔬 Detailed")
                        .on_hover_text(if advanced {
                            "Finer sampling with a 15 m hex radius and a 0.5° angular step for Radial Sweep. Usually takes longer to calculate."
                        } else {
                            "Use a finer grid to see more detail. Calculation usually takes longer."
                        })
                        .clicked()
                    {
                        self.coverage_hex_resolution_m = 15.0;
                        self.mesh.config.coverage_hex_resolution_m = 15.0;
                        self.coverage_angular_resolution_deg = 0.5;
                        coverage_changed = true;
                    }
                });

                ui.small(format!(
                    "Requested cell radius {}",
                    self.unit_system.height(self.coverage_hex_resolution_m)
                )).on_hover_text("Requested distance from the center of a map cell to its corner. The run can use larger cells to stay within calculation limits.");
                ui.label("Default evaluation radius around a site");
                let range_slider = crate::app::units::distance_slider(
                    ui,
                    self.unit_system,
                    &mut self.coverage_range_m,
                    100.0..=500_000.0,
                    "",
                    "Set how far to check for coverage around sites that use the default. Larger radii can take much longer to calculate.",
                );
                let range_released = range_slider.drag_stopped()
                    || (range_slider.changed() && !range_slider.dragged());

                if range_slider.changed() {
                    self.mesh.config.coverage_range_m = self.coverage_range_m;
                }

                if range_released {
                    coverage_changed = true;
                }

                let overrides = self
                    .mesh
                    .nodes()
                    .filter(|node| node.coverage_range_m.is_some())
                    .count();
                if overrides > 0 {
                    ui.small(format!(
                        "{overrides} sites have individual radius overrides"
                    ));
                }
                // Pre-flight estimate. Benchmark calibration is skipped when ambient-noise atmospherics
                // or local DSM surfaces are configured, since the benchmark did not measure those.
                {
                    let geometry_for = |range: Option<f64>| {
                        crate::coverage_eta::CoverageGeometry::for_full_run(
                            range.unwrap_or(self.coverage_range_m),
                            self.coverage_hex_resolution_m,
                            self.coverage_angular_resolution_deg,
                        )
                    };
                    let geometries: Vec<_> = self
                        .mesh
                        .nodes()
                        .filter(|node| {
                            coverage_node_is_evaluated(
                                node,
                                &self.selected_nodes,
                                self.effective_coverage_merge_mode(),
                            )
                        })
                        .filter_map(|node| self.mesh.resolve_node(node.id))
                        .map(|node| geometry_for(node.coverage_range_m))
                        .chain(std::iter::repeat_n(geometry_for(None), ham_locations))
                        .collect();
                    let mut work = crate::coverage_eta::CoverageWork::default();
                    let benchmark_features = self.mesh.config.ambient_noise.atmospheric.is_none()
                        && self.propagation_settings.itm_dsm.local_surfaces.is_empty();
                    for geometry in &geometries {
                        work.add_node(
                            geometry.range_m,
                            geometry.resolution_m,
                            geometry.angular_deg,
                            self.coverage_algorithm,
                        );
                    }
                    let eval_node_count = work.nodes;
                    let total_est_hexes = work.cells.round() as u64;
                    let key = crate::coverage_eta::CoverageTimingKey {
                        algorithm: self.coverage_algorithm,
                        model: self.propagation_settings.model.coverage_model(),
                        clutter: self.land_cover_config.enabled,
                        measured_surface: self.propagation_settings.model
                            == crate::engine::propagation::PropagationModel::ItmLongleyRice
                            && self.propagation_settings.itm_dsm.land_cover_blobs,
                    };
                    let (cost_label, cost_color, cost_tooltip) = match if benchmark_features {
                        self.coverage_eta.estimate_calibrated_nodes(
                            key,
                            work,
                            &self.propagation_settings,
                            &geometries,
                        )
                    } else {
                        self.coverage_eta.estimate(key, work)
                    } {
                        Some((seconds, calibrated)) => {
                            let color = if seconds < 10.0 {
                                egui::Color32::from_rgb(58, 170, 76)
                            } else if seconds < 60.0 {
                                egui::Color32::from_rgb(220, 160, 35)
                            } else {
                                egui::Color32::from_rgb(220, 80, 70)
                            };
                            if advanced {
                                let basis = if calibrated {
                                    "Uses measured timings for coverage settings within the benchmark's tested ranges"
                                } else {
                                    "Rough time estimate based on the current settings"
                                };
                                (
                                    format!(
                                        "Next selection run ≈ {}",
                                        crate::coverage_eta::format_coverage_eta(seconds)
                                    ),
                                    color,
                                    format!(
                                        "{basis}. Downloads and LiDAR preparation can add time. Cached results can finish sooner."
                                    ),
                                )
                            } else {
                                (
                                    format!("Next selection run ≈ {}", crate::coverage_eta::format_coverage_eta(seconds)),
                                    color,
                                    "Approximate calculation estimate for the selected sites and radius. Downloads can add time; cached coverage finishes sooner.".to_string(),
                                )
                            }
                        }
                        None => (
                            "No nodes selected".to_string(),
                            ui.visuals().weak_text_color(),
                            if advanced {
                                "Select radio nodes or amateur-license locations to calculate coverage. Ctrl+A selects all network nodes.".to_string()
                            } else {
                                "Select radio nodes to calculate coverage. Ctrl+A selects all network nodes.".to_string()
                            },
                        ),
                    };

                    ui.horizontal_wrapped(|ui| {
                        if advanced {
                            ui.label(format!("≈{} hexes ({eval_node_count} nodes):", grouped_thousands(total_est_hexes as f64)))
                                .on_hover_text("Approximate sum of per-node coverage cells, including range overrides and automatic grid limits. Overlapping nodes are counted separately; the merged map may contain fewer cells.");
                        }
                        let (rect, response) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                        ui.painter().circle_filled(rect.center(), 4.0, cost_color);
                        response.on_hover_text(&cost_tooltip);
                        ui.colored_label(cost_color, cost_label)
                            .on_hover_text(cost_tooltip);
                        if advanced
                            && ui.add(egui::Button::new("Benchmark…").selected(self.show_performance_window).frame(true)).on_hover_text("Open the benchmark to improve calculation time estimates for Coverage and Site Finder.").clicked()
                        {
                            self.show_performance_window = !self.show_performance_window;
                        }
                    });
                }

                if advanced {
                    egui::CollapsingHeader::new("Calculation options").show(ui, |ui| {


                let res_slider1 = crate::app::units::height_slider(
                    ui,
                    self.unit_system,
                    &mut self.coverage_hex_resolution_m,
                    1.0..=1000.0,
                    "Hex radius",
                    1.0,
                    "Set the requested radius from the center of a cell to a corner. Smaller cells add map detail and take more time to calculate and draw.",
                );
                if res_slider1.changed() {
                    self.mesh.config.coverage_hex_resolution_m = self.coverage_hex_resolution_m;
                }
                let res_released = res_slider1.drag_stopped()
                    || (res_slider1.changed() && !res_slider1.dragged());

            coverage_changed |= res_released;
                ui.horizontal_wrapped(|ui| {
                    ui.label("Algorithm");
                    if ui
                        .selectable_value(
                            &mut self.coverage_algorithm,
                            CoverageAlgorithm::VertexGrid,
                            "Vertex Grid",
                        )
                        .on_hover_text("Sample a hexagonal grid for a continuous coverage map.")
                        .changed()
                    {
                        coverage_changed = true;
                    }
                    if ui
                        .selectable_value(
                            &mut self.coverage_algorithm,
                            CoverageAlgorithm::RadialSweep,
                            "Radial Sweep",
                        )
                        .on_hover_text("Cast outward rays for faster coverage estimates that can have gaps at long range.")
                        .changed()
                    {
                        coverage_changed = true;
                    }
                });

            if self.coverage_algorithm == CoverageAlgorithm::RadialSweep {
                let step = ui.add(crate::app::ui::slider(&mut self.coverage_angular_resolution_deg, 0.1..=10.0).text("Angular step (°)"))
                    .on_hover_text("Angular spacing between radial sweep rays. Smaller steps calculate more paths; grid calculations do not use this control.");
                coverage_changed |= step.drag_stopped() || (step.changed() && !step.dragged());
            }
                if ui
                    .add_enabled(overrides > 0, egui::Button::new(format!("Reset all {overrides} range overrides")))
                    .on_hover_text("Clear all individual coverage ranges so that nodes use the network-wide default.")
                    .on_disabled_hover_text("No sites have individual coverage range overrides to reset.")
                    .clicked()
                {
                    let ids: Vec<crate::graph::models::NodeId> =
                        self.mesh.nodes().map(|n| n.id).collect();
                    self.reset_node_coverage_ranges(&ids);
                    coverage_changed = true;
                }

        }).header_response.on_hover_text("Exact sampling, calculation algorithm, and a reset of range overrides across the entire network.");
                }
                ui.separator();
                if advanced {
                    ui.small(format!(
                        "{} · {:.1} MHz",
                        self.propagation_settings.model.label(),
                        self.mesh.frequency_mhz
                    ));
                    ui.small(format!(
                        "Clutter {} · Link threshold {:.1} dB",
                        if self.land_cover_config.enabled {
                            "on"
                        } else {
                            "off"
                        },
                        self.global_snr_threshold
                    ));
                    ui.horizontal_wrapped(|ui| {
                if ui.add(egui::Button::new("Propagation…").selected(self.show_settings_window).frame(true)).on_hover_text("Show or hide application-wide propagation-model settings.").clicked() { self.show_settings_window = !self.show_settings_window; }
                if ui.add(egui::Button::new("Frequency…").selected(self.show_network_frequency_window).frame(true)).on_hover_text("Show or hide Network Frequency settings for the network and node frequency overrides.").clicked() { self.show_network_frequency_window = !self.show_network_frequency_window; }
                if ui.add(egui::Button::new("Clutter…").selected(self.show_land_cover_settings).frame(true)).on_hover_text("Show or hide land-cover settings for RF propagation, independently of map-layer visibility.").clicked() { self.show_land_cover_settings = !self.show_land_cover_settings; }
                if ui.add(egui::Button::new("Thresholds…").selected(self.show_fade_margin_window).frame(true)).on_hover_text("Show or hide Fade Margin Settings for coverage colors and the visible-link threshold.").clicked() { self.show_fade_margin_window = !self.show_fade_margin_window; }
                if ui.add(egui::Button::new("Layer appearance…").selected(self.show_layers_drawer).frame(true)).on_hover_text("Show or hide Layers for coverage opacity, blend, blur, small-cluster filtering, and patterns.").clicked() {
                    self.show_layers_drawer = !self.show_layers_drawer; self.save_map_settings();
                }
            });
                } else {
                    ui.small(format!(
                        "{:.1} MHz · Link threshold {:.1} dB",
                        self.mesh.frequency_mhz, self.global_snr_threshold
                    ));
                }
                if coverage_changed {
                    self.packet_delivery.hide_probability_overlay();
                    self.save_network();
                    self.trigger_coverage_for_selection(ui.ctx(), false);
                }
                ui.separator();
                self.show_coverage_results(ui, total_selected);
            },
        );
    }
    fn show_coverage_results(&mut self, ui: &mut egui::Ui, selected_sites: usize) {
        use crate::app::coverage_workspace::ActiveCoverageOverlay;

        ui.strong("Results");
        let overlay = self.active_coverage_overlay();
        match overlay {
            ActiveCoverageOverlay::HeightImpact => {
                ui.small(
                    "The map is showing Height Study impact. Results here describe RF coverage.",
                );
            }
            ActiveCoverageOverlay::PacketDelivery => {
                ui.small("The map is showing Packet Delivery probabilities. Results here describe RF coverage.");
            }
            ActiveCoverageOverlay::Rf => {}
        }
        if self.coverage_request_preview && self.is_calculating_coverage {
            ui.label(format!(
                "Calculating drag preview · {} · {}",
                self.coverage_run_algorithm.label(),
                self.coverage_backend.label()
            ));
        } else if self.pending_coverage_request.is_some() {
            ui.label("Waiting for approval to prepare terrain.");
        } else if self.is_calculating_coverage {
            let phase = self
                .coverage_phases
                .active()
                .map_or("Preparing coverage", |(_, step)| step.phase.label());
            let scope = if self.coverage_all_sites {
                "all eligible network radios"
            } else {
                "the selection"
            };
            ui.label(format!("{phase} for {scope}…"));
            if ui
                .button("Calculation Progress…")
                .on_hover_text(
                    "See terrain, solver, and map preparation progress, or stop the calculation.",
                )
                .clicked()
            {
                self.show_calculation_dialog = true;
            }
        } else if self.coverage_canceled {
            ui.label("Coverage calculation canceled.");
        } else if self.coverage_display_preview {
            ui.label(format!(
                "Drag preview · {} · {}",
                self.coverage_run_algorithm.label(),
                self.coverage_backend.label()
            ));
        } else if self.current_full_coverage().is_none() {
            ui.label(if selected_sites == 0 {
                "Select an eligible radio to calculate coverage."
            } else {
                "Waiting for a coverage calculation."
            });
        }

        let Some(run) = self.current_full_coverage() else {
            if overlay == ActiveCoverageOverlay::Rf
                && !self.coverage_cache.is_empty()
                && self.coverage_display_preview
                && !self.coverage_request_preview
                && !self.coverage_canceled
            {
                ui.small("The map still shows an earlier drag preview.");
            } else if overlay == ActiveCoverageOverlay::Rf
                && (!self.previous_coverage_cache.is_empty()
                    || (!self.coverage_cache.is_empty()
                        && self.coverage_cache_complete
                        && !self.coverage_display_preview))
            {
                ui.small("The map retains coverage from an earlier run.");
            }
            return;
        };

        ui.strong(run.scope());
        let needs_terrain = run.outcome.unavailable_paths > 0;
        if run.outcome.visible_cells == 0 {
            ui.label(if needs_terrain {
                "No usable coverage returned. Terrain data is incomplete."
            } else {
                "No cells met this run’s coverage criteria."
            });
        } else {
            ui.label(format!(
                "{} coverage cells",
                grouped_thousands(run.outcome.visible_cells as f64)
            ));
        }
        if let Some(duration) = run.duration_ms {
            let duration = if duration < 1000 {
                format!("{duration} ms")
            } else {
                format!("{:.1} s", duration as f64 / 1000.0)
            };
            ui.small(format!("Completed in {duration}"));
        }
        if needs_terrain {
            ui.label(format!("Missing terrain for {} path evaluations.", grouped_thousands(run.outcome.unavailable_paths as f64)))
                .on_hover_text("A cell can show coverage from one site even if a path from another site could not be evaluated. Serving-site choices and redundancy may be incomplete.");
        }
        egui::CollapsingHeader::new("Run details")
            .show(ui, |ui| ui.small(run.description()))
            .header_response
            .on_hover_text("Inspect the solver, grid, test radio, and data limitations recorded for this completed run.");
        if overlay == ActiveCoverageOverlay::Rf {
            egui::CollapsingHeader::new("Coverage map key")
                .show(ui, |ui| show_coverage_map_key(ui, run))
                .header_response
                .on_hover_text(
                    "Explain the active RF colors, evaluation boundaries, and link arrows.",
                );
        }
        if needs_terrain && ui.button("Terrain Sources…")
            .on_hover_text("Check available DEM sources and offline settings for the areas with missing terrain.")
            .clicked()
        {
            self.show_terrain_settings_window = true;
        }

        if self.coverage_population_rx.is_some() {
            ui.label("Estimated population · Sampling raster data…");
        } else if self.population_manager.is_loading_data() {
            ui.label("Estimated population · Loading raster data…");
        } else if let Some(pop) = self.coverage_population {
            let sampled: usize = pop.band_sampled.iter().sum();
            let missing: usize = pop.band_missing.iter().sum();
            if sampled == 0 && missing > 0 {
                ui.label("Estimated population · Unavailable")
                    .on_hover_text("No usable population pixels cover this run’s footprint. Recalculating can retry a failed population raster download.");
            } else if sampled > 0 {
                let count = grouped_thousands(pop.total);
                let label = if missing > 0 {
                    format!("Estimated population · {count} (partial)")
                } else {
                    format!("Estimated population · {count}")
                };
                ui.strong(label);
                if missing > 0 {
                    ui.small(format!(
                        "Population data missing at {} of {} cell centers.",
                        grouped_thousands(missing as f64),
                        grouped_thousands((sampled + missing) as f64)
                    ));
                }
                egui::CollapsingHeader::new("Population by fade margin")
                    .show(ui, |ui| show_population_bands(ui, pop))
                    .header_response
                    .on_hover_text("Each cell contributes to one fade-margin band. A share is shown only when the covered and free-space footprints are fully sampled.");
            }
        }
    }
}

fn show_coverage_map_key(
    ui: &mut egui::Ui,
    run: &crate::app::coverage_report::CoverageReportSource,
) {
    use crate::coverage_bands::SignalBand;

    let swatch = |ui: &mut egui::Ui, rgb: (u8, u8, u8), label: &str| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
        ui.painter()
            .rect_filled(rect, 2.0, egui::Color32::from_rgb(rgb.0, rgb.1, rgb.2));
        ui.small(label);
    };
    match run.facts.merge_mode {
        CoverageMergeMode::Redundancy => {
            ui.small(format!(
                "Sites reaching {:.1} dB fade margin in each cell",
                run.facts.colors.marginal
            ));
            ui.horizontal_wrapped(|ui| {
                swatch(ui, (255, 0, 0), "0");
                swatch(ui, (255, 255, 0), "1");
                swatch(ui, (255, 165, 0), "2");
                swatch(ui, (0, 200, 0), "3+");
            });
        }
        CoverageMergeMode::BestUnit | CoverageMergeMode::UniqueCoverage if run.nodes.len() > 1 => {
            ui.small(if run.facts.merge_mode == CoverageMergeMode::BestUnit {
                "Each color identifies a serving site. Hover over a cell for its site and margin."
            } else {
                "Colored cells show the selected site’s unique contribution. Hover over a cell for site details."
            });
        }
        _ => {
            let colors = run.facts.colors;
            ui.horizontal_wrapped(|ui| {
                swatch(
                    ui,
                    SignalBand::Good.rgb(),
                    &format!("Good ≥ {:.1} dB", colors.good),
                );
                swatch(
                    ui,
                    SignalBand::Fair.rgb(),
                    &format!("Fair ≥ {:.1} dB", colors.fair),
                );
                swatch(
                    ui,
                    SignalBand::Marginal.rgb(),
                    &format!("Marginal > {:.1} dB", colors.marginal),
                );
                swatch(
                    ui,
                    SignalBand::Poor.rgb(),
                    &format!("Poor ≤ {:.1} dB", colors.marginal),
                );
            });
            if colors.smooth {
                ui.small("Intermediate shades show fade margins between band colors.");
            }
        }
    }
    ui.small(format!(
        "Coverage cutoff {:.1} dB. Arrows show the direction of calculated network links.",
        run.facts.cutoff_db
    ));
    ui.horizontal_wrapped(|ui| swatch(ui, (140, 80, 200), "Terrain unavailable"));
    ui.small("Range rings mark how far the current selection is set to evaluate. Blank areas can be below the cutoff or outside the evaluated area.");
}

fn show_coverage_comparisons(
    ui: &mut egui::Ui,
    selection: &CoverageSelection,
    advanced: bool,
    selected: &mut CoverageMergeMode,
) -> bool {
    let before_mode = *selected;
    if selection.supports(CoverageMergeMode::BestUnit) {
        ui.separator();
        ui.label("Multi-site coverage");
        let effective = selection.effective(*selected, advanced);
        egui::ComboBox::from_id_salt("coverage_question")
            .selected_text(coverage_mode_label(effective))
            .show_ui(ui, |ui| {
                for (mode, tooltip) in [
                    (
                        CoverageMergeMode::MaxFadeMargin,
                        "Color each cell by the strongest fade margin from the selected sites.",
                    ),
                    (
                        CoverageMergeMode::BestUnit,
                        "Color each cell by which selected site serves it best.",
                    ),
                    (
                        CoverageMergeMode::Redundancy,
                        "Color each cell by how many selected sites qualify to serve it.",
                    ),
                ] {
                    if ui
                        .selectable_label(effective == mode, coverage_mode_label(mode))
                        .on_hover_text(tooltip)
                        .clicked()
                    {
                        *selected = mode;
                    }
                }
            })
            .response
            .on_hover_text("Choose how the map combines coverage from the selected sites.");
        ui.separator();
    } else if advanced && selection.supports(CoverageMergeMode::UniqueCoverage) {
        ui.separator();
        let mut unique = before_mode == CoverageMergeMode::UniqueCoverage;
        if ui
            .checkbox(&mut unique, coverage_mode_label(CoverageMergeMode::UniqueCoverage))
            .on_hover_text("Show only the selected radio's coverage that no other eligible network radio can provide.")
            .changed()
        {
            *selected = if unique {
                CoverageMergeMode::UniqueCoverage
            } else {
                CoverageMergeMode::MaxFadeMargin
            };
        }
        ui.separator();
    }
    *selected != before_mode
}

fn coverage_mode_label(mode: CoverageMergeMode) -> &'static str {
    match mode {
        CoverageMergeMode::MaxFadeMargin => "Strongest signal / fade margin",
        CoverageMergeMode::BestUnit => "Best serving site",
        CoverageMergeMode::Redundancy => "Coverage redundancy",
        CoverageMergeMode::UniqueCoverage => "Unique contribution of one site",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        coverage_node_is_evaluated, free_space_row, grouped_thousands, show_population_bands,
        signal_band_row,
    };
    use crate::app::CoverageMergeMode;
    use crate::app::coverage_workspace::CoverageSelection;
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn a_multi_site_choice_applies_in_both_modes_and_resumes_after_single_site_coverage() {
        let selection = CoverageSelection {
            radios: 2,
            selected_node_count: 2,
            amateur_locations: 0,
        };
        let authored = CoverageMergeMode::Redundancy;
        let one_site = CoverageSelection {
            radios: 1,
            selected_node_count: 1,
            amateur_locations: 0,
        };
        assert_eq!(selection.effective(authored, true), authored);
        assert_eq!(
            one_site.effective(authored, true),
            CoverageMergeMode::MaxFadeMargin
        );
        assert_eq!(selection.effective(authored, false), authored);
        assert_eq!(selection.effective(authored, true), authored);
    }

    #[test]
    fn coverage_comparison_controls_follow_eligible_selection_in_both_modes() {
        for advanced in [false, true] {
            for (radios, selected_node_count, amateur_locations, shows_multi, shows_unique) in [
                (0, 0, 0, false, false),
                (1, 1, 0, false, advanced),
                (1, 2, 0, false, false),
                (2, 2, 0, true, false),
                (1, 1, 1, true, false),
            ] {
                let selection = CoverageSelection {
                    radios,
                    selected_node_count,
                    amateur_locations,
                };
                let mut saved = CoverageMergeMode::BestUnit;
                let output =
                    egui::Context::default().run_test_frame(egui::RawInput::default(), |ui| {
                        assert!(!super::show_coverage_comparisons(
                            ui, &selection, advanced, &mut saved,
                        ));
                    });
                let labels: Vec<_> = output
                    .shapes
                    .iter()
                    .filter_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) => Some(text.galley.text()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    labels.contains(&"Best serving site"),
                    shows_multi,
                    "{labels:?}"
                );
                assert_eq!(
                    labels.contains(&"Unique contribution of one site"),
                    shows_unique,
                    "{labels:?}"
                );
                assert_eq!(saved, CoverageMergeMode::BestUnit);
            }
        }
    }

    #[test]
    fn test_radio_editor_swaps_the_summary_for_controls_and_can_reset() {
        let ctx = egui::Context::default();
        ctx.global_style_mut(|style| style.animation_time = 0.0);
        let defaults = super::default_coverage_test_node();
        let mut radio = defaults.clone();
        radio.tx_power_dbm = Some(12.0);
        radio.antenna_height_agl = Some(7.0);
        let mut draw = |events| {
            let mut changed = false;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    changed = super::show_test_radio(
                        ui,
                        &mut radio,
                        super::UnitSystem::UsCustomary,
                        false,
                    );
                },
            );
            let labels = output
                .shapes
                .into_iter()
                .filter_map(|shape| match shape.shape {
                    egui::Shape::Text(text) => Some((
                        text.galley.text().to_owned(),
                        text.galley.rect.translate(text.pos.to_vec2()).center(),
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>();
            (changed, labels)
        };
        let find_label = |labels: &[(String, egui::Pos2)], prefix: &str| {
            labels
                .iter()
                .find(|(text, _)| text.starts_with(prefix))
                .map(|(_, pos)| *pos)
        };
        let pointer = |pos, pressed| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        let (_, closed) = draw(vec![]);
        assert!(find_label(&closed, "TX 12 dBm").is_some());
        assert!(find_label(&closed, "TX Power").is_none());
        let header = find_label(&closed, "Edit test radio").unwrap();

        draw(pointer(header, true));
        let (changed, open) = draw(pointer(header, false));
        assert!(!changed);
        assert!(find_label(&open, "TX 12 dBm").is_none());
        assert!(find_label(&open, "TX Power").is_some());
        let reset = find_label(&open, "Reset to defaults").unwrap();

        draw(pointer(reset, true));
        assert!(draw(pointer(reset, false)).0);
        draw(pointer(header, true));
        let (changed, closed) = draw(pointer(header, false));
        assert!(!changed);
        assert!(find_label(&closed, "TX 22 dBm · RX -105 dBm").is_some());
        assert_eq!(radio, defaults);
    }

    #[test]
    fn multi_site_menu_applies_a_picked_comparison_in_both_modes() {
        let selection = CoverageSelection {
            radios: 2,
            selected_node_count: 2,
            amateur_locations: 0,
        };
        for advanced in [false, true] {
            let ctx = egui::Context::default();
            ctx.global_style_mut(|style| style.animation_time = 0.0);
            let mut selected = CoverageMergeMode::MaxFadeMargin;
            let mut draw = |events| {
                let mut changed = false;
                let output = ctx.run_test_frame(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        changed = super::show_coverage_comparisons(
                            ui,
                            &selection,
                            advanced,
                            &mut selected,
                        );
                    },
                );
                let labels = output
                    .shapes
                    .into_iter()
                    .filter_map(|shape| match shape.shape {
                        egui::Shape::Text(text) => Some((
                            text.galley.text().to_owned(),
                            text.galley.rect.translate(text.pos.to_vec2()).center(),
                        )),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                (changed, labels)
            };
            let click = |pos, pressed| {
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]
            };
            let (_, labels) = draw(vec![]);
            let (_, dropdown) = labels
                .iter()
                .find(|(text, _)| text == "Strongest signal / fade margin")
                .expect("multi-site dropdown is visible");
            draw(click(*dropdown, true));
            draw(click(*dropdown, false));
            let (_, choices) = draw(vec![]);
            assert!(
                !choices
                    .iter()
                    .any(|(text, _)| text.contains("Unique contribution"))
            );
            let (_, redundancy) = choices
                .iter()
                .find(|(text, _)| text == "Coverage redundancy")
                .expect("redundancy is offered");
            draw(click(*redundancy, true));
            assert!(draw(click(*redundancy, false)).0);
            assert_eq!(
                selection.effective(selected, advanced),
                CoverageMergeMode::Redundancy
            );
        }
    }

    #[test]
    fn comparison_modes_require_eligible_sites_and_unique_network_target() {
        let none = CoverageSelection {
            radios: 0,
            selected_node_count: 3,
            amateur_locations: 0,
        };
        assert!(none.supports(CoverageMergeMode::MaxFadeMargin));
        assert!(!none.supports(CoverageMergeMode::BestUnit));
        assert!(!none.supports(CoverageMergeMode::UniqueCoverage));
        let single = CoverageSelection {
            radios: 1,
            selected_node_count: 1,
            amateur_locations: 0,
        };
        assert!(single.supports(CoverageMergeMode::UniqueCoverage));
        assert_eq!(
            single.effective(CoverageMergeMode::UniqueCoverage, false),
            CoverageMergeMode::MaxFadeMargin
        );
        assert!(!single.supports(CoverageMergeMode::Redundancy));
        let mixed = CoverageSelection {
            radios: 1,
            selected_node_count: 1,
            amateur_locations: 1,
        };
        assert!(mixed.supports(CoverageMergeMode::BestUnit));
        assert!(!mixed.supports(CoverageMergeMode::UniqueCoverage));
        let with_marker = CoverageSelection {
            radios: 1,
            selected_node_count: 2,
            amateur_locations: 0,
        };
        assert!(!with_marker.supports(CoverageMergeMode::UniqueCoverage));
        let amateurs = CoverageSelection {
            radios: 0,
            selected_node_count: 0,
            amateur_locations: 2,
        };
        assert!(amateurs.supports(CoverageMergeMode::Redundancy));
        assert!(!amateurs.supports(CoverageMergeMode::UniqueCoverage));
    }

    use eframe::egui;

    fn estimate_coverage_cells(
        ranges: impl Iterator<Item = Option<f64>>,
        global_range_m: f64,
        resolution_m: f64,
    ) -> (usize, u64) {
        let mut work = crate::coverage_eta::CoverageWork::default();
        for range in ranges {
            work.add_node(
                range.unwrap_or(global_range_m),
                resolution_m,
                1.0,
                crate::app::CoverageAlgorithm::VertexGrid,
            );
        }
        (work.nodes, work.cells.round() as u64)
    }

    #[test]
    fn coverage_estimate_excludes_ineligible_selected_nodes() {
        use crate::graph::models::{NodeProfile, NodeType};
        let selected = [1].into_iter().collect();
        for node in [
            NodeProfile {
                id: 1,
                enabled: false,
                ..Default::default()
            },
            NodeProfile {
                id: 1,
                hidden: true,
                ..Default::default()
            },
            NodeProfile {
                id: 1,
                node_type: NodeType::Marker,
                ..Default::default()
            },
        ] {
            assert!(!coverage_node_is_evaluated(
                &node,
                &selected,
                CoverageMergeMode::MaxFadeMargin
            ));
        }
    }

    #[test]
    fn coverage_estimate_includes_unique_coverage_comparison_nodes() {
        let node = crate::graph::models::NodeProfile {
            id: 2,
            ..Default::default()
        };
        let selected = [1].into_iter().collect();
        assert!(coverage_node_is_evaluated(
            &node,
            &selected,
            CoverageMergeMode::UniqueCoverage
        ));
        assert!(!coverage_node_is_evaluated(
            &node,
            &selected,
            CoverageMergeMode::MaxFadeMargin
        ));
    }

    #[test]
    fn coverage_estimate_has_no_nodes_for_an_empty_selection() {
        let node = crate::graph::models::NodeProfile::default();
        assert!(!coverage_node_is_evaluated(
            &node,
            &Default::default(),
            CoverageMergeMode::MaxFadeMargin
        ));
    }

    #[test]
    fn coverage_estimate_respects_the_engine_cell_limit() {
        assert_eq!(
            estimate_coverage_cells([None, None].into_iter(), 500_000.0, 1.0),
            (2, 240_000)
        );
    }

    #[test]
    fn coverage_estimate_uses_the_engine_minimum_resolution() {
        assert_eq!(
            estimate_coverage_cells([None].into_iter(), 1_000.0, 1.0),
            (1, 12_092)
        );
    }

    #[test]
    fn coverage_estimate_honors_each_node_range() {
        assert_eq!(
            estimate_coverage_cells([Some(5_000.0), None].into_iter(), 10_000.0, 100.0),
            (2, 15_115)
        );
    }

    #[test]
    fn coverage_estimate_is_zero_without_nodes() {
        assert_eq!(
            estimate_coverage_cells(std::iter::empty(), 10_000.0, 100.0),
            (0, 0)
        );
    }

    /// Renders the readout through real egui widgets and returns the text it
    /// emitted, one entry per label. No window, no GPU — a layout pass is enough
    /// to prove the widgets accept the strings and lay them out.
    fn render_bands(pop: crate::app::CoveragePopulation) -> Vec<String> {
        let ctx = egui::Context::default();
        let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            show_population_bands(ui, pop)
        });
        output
            .shapes
            .into_iter()
            .filter_map(|clipped| match clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_readout_renders_a_row_per_band_over_the_denominator() {
        let rendered = render_bands(crate::app::CoveragePopulation {
            good: 32_150.0,
            fair: 15_222.0,
            marginal: 788.0,
            poor: 1_234.0,
            total: 49_394.0,
            free_space: 100_000.0,
            ..Default::default()
        });

        assert_eq!(
            rendered,
            vec![
                "Good      32% -  32,150",
                "Fair      15% -  15,222",
                "Marginal   1% -     788",
                "Poor       1% -   1,234",
                "Ideal           100,000",
            ],
            "unexpected readout contents"
        );
        // The whole point of the layout: what egui actually receives is padded
        // to one width, so nothing shifts as the numbers change.
        assert!(
            rendered.iter().all(|row| row.len() == rendered[0].len()),
            "rendered rows are not the same width: {rendered:?}"
        );
    }

    #[test]
    fn the_readout_survives_having_no_population_data() {
        let rendered = render_bands(crate::app::CoveragePopulation::default());
        assert_eq!(rendered.len(), 5);
        assert!(
            rendered[..4].iter().all(|row| row.contains("?%")),
            "bands should report an unknown share, got {rendered:?}"
        );
    }

    /// The point of the fixed-width layout: a number changing must not move any
    /// column, or the readout jitters as coverage is recalculated.
    #[test]
    fn every_row_puts_its_columns_in_the_same_place() {
        let width = 7;
        let rows = [
            signal_band_row("Good", Some(66.0), " 66,000", width),
            signal_band_row("Fair", Some(9.4), " 15,222", width),
            signal_band_row("Marginal", Some(0.6), "    788", width),
            signal_band_row("Good", None, "      0", width),
            free_space_row("100,000", width),
        ];

        let lengths: Vec<usize> = rows.iter().map(|r| r.len()).collect();
        assert!(
            lengths.windows(2).all(|w| w[0] == w[1]),
            "rows differ in length: {rows:#?}"
        );
        let count_starts: Vec<usize> = rows.iter().map(|r| r.len() - width).collect();
        assert!(
            count_starts.windows(2).all(|w| w[0] == w[1]),
            "count column starts at different offsets: {rows:#?}"
        );
    }

    #[test]
    fn a_row_reads_as_percent_then_count() {
        assert_eq!(
            signal_band_row("Good", Some(66.0), "66,000", 6),
            "Good      66% - 66,000"
        );
        assert_eq!(
            signal_band_row("Marginal", Some(0.4), "   788", 6),
            "Marginal   0% -    788"
        );
    }

    /// Percentages are reported to whole numbers, so 66.5 must not render as
    /// "66.5%" and blow the column width.
    #[test]
    fn shares_round_to_whole_percent() {
        assert!(signal_band_row("Good", Some(66.4), "1", 1).contains(" 66%"));
        assert!(signal_band_row("Good", Some(66.6), "1", 1).contains(" 67%"));
        assert!(signal_band_row("Good", Some(100.0), "1", 1).contains("100%"));
    }

    #[test]
    fn an_unknown_share_is_marked_rather_than_shown_as_zero() {
        let row = signal_band_row("Good", None, "0", 1);
        assert!(row.contains("?%"), "{row}");
        assert!(!row.contains("0%"), "{row}");
    }

    #[test]
    fn population_counts_are_grouped_in_thousands() {
        assert_eq!(grouped_thousands(0.0), "0");
        assert_eq!(grouped_thousands(788.0), "788");
        assert_eq!(grouped_thousands(1_000.0), "1,000");
        assert_eq!(grouped_thousands(32_150.0), "32,150");
        assert_eq!(grouped_thousands(1_234_567.0), "1,234,567");
    }

    #[test]
    fn fractional_people_round_to_whole_ones() {
        assert_eq!(grouped_thousands(15_221.6), "15,222");
        assert_eq!(grouped_thousands(999.4), "999");
        // Rounding up across a grouping boundary must still insert the comma.
        assert_eq!(grouped_thousands(999.5), "1,000");
    }

    /// The readout right-aligns these into a fixed column, so a stray separator
    /// after a sign would push the whole column out of line.
    #[test]
    fn a_negative_estimate_is_not_grouped() {
        assert_eq!(grouped_thousands(-1_500.0), "-1500");
    }
}
