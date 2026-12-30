//! Coverage calculation workbench and population results.

use eframe::egui;

use crate::app::coverage_workspace::{
    CoverageSelection, whole_hex_radius, whole_hex_radius_bounds,
};
use crate::app::ui::{number_input, numeric_field};
use crate::app::units::{MAX_ANTENNA_HEIGHT_M, UnitSystem, height_input};
use crate::app::{CoverageAlgorithm, CoverageMergeMode, CoverageMode, RidgeCastApp};
use crate::coverage_run::single_radio_hex_radius_bounds_m;
use crate::coverage_workspace::default_coverage_test_node;
use crate::graph::models::NodeProfile;

fn hex_radius_input(
    ui: &mut egui::Ui,
    units: UnitSystem,
    meters: &mut f64,
    bounds: std::ops::RangeInclusive<u32>,
) -> bool {
    let previous = whole_hex_radius(units, &bounds, *meters);
    let mut radius = previous;
    let unit = units.short_unit();
    let adjustable = bounds.start() < bounds.end();
    let field = numeric_field(
        ui,
        "Hex radius",
        crate::app::ui::drag_value(&mut radius)
            .range(bounds.clone())
            .suffix(format!(" {unit}"))
            .update_while_editing(false),
        "Enter a whole-number radius from a cell center to its corner.",
    );
    let slider = ui.scope(|ui| {
        ui.spacing_mut().slider_width = ui.available_width();
        ui.add_enabled(
            adjustable,
            crate::app::ui::slider(&mut radius, bounds.clone())
                .logarithmic(true)
                .show_value(false),
        )
        .labelled_by(field.id)
        .on_hover_text("Drag to change the radius from a cell center to its corner. Smaller cells take longer to calculate.")
        .on_disabled_hover_text("Only one whole-number cell radius fits this run. Reduce the evaluation range or select fewer sites to widen the limits.")
    }).inner;
    ui.columns(2, |ends| {
        ends[0]
            .small(format!("Finest · {} {unit}", bounds.start()))
            .on_hover_text("Smallest whole-number cell radius that fits the coverage cell budget.");
        ends[1].with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
            ui.small(format!("Coarsest · {} {unit}", bounds.end()))
                .on_hover_text(
                    "Largest whole-number cell radius allowed for this evaluation range.",
                );
        });
    });
    if radius != previous {
        *meters = units.meters_from_short_unit(f64::from(radius));
    }
    field.drag_stopped()
        || slider.drag_stopped()
        || (radius != previous && !field.dragged() && !slider.dragged())
}

/// Estimate one fresh coverage solve at the default radius with available geodata.
fn single_site_coverage_work(
    range_m: f64,
    resolution_m: f64,
    angular_deg: f64,
    algorithm: CoverageAlgorithm,
) -> (
    crate::coverage_eta::CoverageGeometry,
    crate::coverage_eta::CoverageWork,
) {
    let geometry =
        crate::coverage_eta::CoverageGeometry::for_full_run(range_m, resolution_m, angular_deg);
    let mut work = crate::coverage_eta::CoverageWork::default();
    work.add_node(
        geometry.range_m,
        geometry.resolution_m,
        geometry.angular_deg,
        algorithm,
    );
    (geometry, work)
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
            for (caption, value, target, bounds, unit, tooltip) in [
                ("TX Power", &mut radio.tx_power_dbm, &mut test_node.tx_power_dbm, super::rf_settings::TX_POWER_DBM, "dBm",
                    "Transmit power of the test radio in RX coverage."),
                ("RX Sensitivity", &mut radio.rx_sensitivity_dbm, &mut test_node.rx_sensitivity_dbm, super::rf_settings::RX_SENSITIVITY_DBM, "dBm",
                    "Rated receiver sensitivity used in TX coverage. Sensitivity helps derive the noise floor when no noise figure is specified."),
                ("Antenna Gain", &mut radio.antenna_gain_dbi, &mut test_node.antenna_gain_dbi, super::rf_settings::ANTENNA_GAIN_DBI, "dBi",
                    "Antenna gain applies in both directions. A small handheld or whip antenna is typically 0–3 dBi."),
                ("System loss", &mut radio.system_loss_db, &mut test_node.system_loss_db, super::rf_settings::SYSTEM_LOSS_DB, "dB",
                    "Feedline and other system losses of the test radio."),
            ] {
                let previous = *value;
                let response = numeric_field(ui, caption, number_input(value, bounds, 0.1, unit), tooltip);
                let edited = *value != previous;
                if edited {
                    *target = Some(*value);
                }
                changed |= response.drag_stopped() || (edited && !response.dragged());
            }

            let previous_height = radio.antenna_height_agl;
            let response = height_input(
                ui,
                units,
                &mut radio.antenna_height_agl,
                0.0..=MAX_ANTENNA_HEIGHT_M,
                "Antenna Height",
                0.1,
                "Antenna height above ground level (AGL) of the test radio.",
            );
            let edited = radio.antenna_height_agl != previous_height;
            if edited {
                test_node.antenna_height_agl = Some(radio.antenna_height_agl);
            }
            changed |= response.drag_stopped() || (edited && !response.dragged());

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
            "TX {:.1} dBm · RX {:.1} dBm · Gain {:.1} dBi",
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
    /// when a numeric edit is committed, so dragging never starts a run per frame. A question the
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
                        .radio_value(&mut self.coverage_settings.mode, CoverageMode::TxCoverage, "TX")
                        .on_hover_text("Predict where a test radio can hear the selected sites. The displayed signal margin does not guarantee decoding.")
                        .changed()
                    {
                        coverage_changed = true;
                    }
                    if ui
                        .radio_value(&mut self.coverage_settings.mode, CoverageMode::RxCoverage, "RX")
                        .on_hover_text("Predict where the selected sites can hear a test radio. The displayed signal margin does not guarantee decoding.")
                        .changed()
                    {
                        coverage_changed = true;
                    }
                    if ui.radio_value(&mut self.coverage_settings.mode, CoverageMode::TwoWayCoverage, "Two-way")
                        .on_hover_text(if advanced {
                            "Require TX and RX to meet the selected threshold with the same site. Combine each site's directional margins before choosing an owner; asymmetric radios and unavailable directions remain explicit. Uses CPU. Meeting a threshold does not guarantee decoding."
                        } else {
                            "Predict where the same site can send and receive at the selected threshold. Meeting that threshold does not guarantee decoding."
                        })
                        .changed() {
                        coverage_changed = true;
                    }
                });

                ui.small(match self.coverage_settings.mode {
                    CoverageMode::TxCoverage => "Site transmits to the test radio",
                    CoverageMode::RxCoverage => "Test radio transmits to the site",
                    CoverageMode::TwoWayCoverage => {
                        "The test radio and the same site must reach each other"
                    }
                });
                ui.separator();
                if !advanced {
                    let radio = self.coverage_settings.test_node.resolve(None);
                    let radio_kind =
                        if self.coverage_settings.test_node == default_coverage_test_node() {
                            "Default"
                        } else {
                            "Custom"
                        };
                    egui::CollapsingHeader::new(format!("{radio_kind} test radio"))
                        .show(ui, |ui| {
                            ui.small(crate::app::coverage_workspace::coverage_test_radio_summary(
                                &radio,
                                self.coverage_settings.mode,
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
                    if let Some(until) = self.coverage_settings.flash_test_node_until {
                        let now = std::time::Instant::now();
                        if now < until {
                            is_flashing = true;
                            ui.ctx().request_repaint();
                            let remaining = until.duration_since(now).as_secs_f32();
                            alpha = (remaining * 10.0).sin().abs() * 0.5;
                        } else {
                            self.coverage_settings.flash_test_node_until = None;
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
                            show_test_radio(
                                ui,
                                &mut self.coverage_settings.test_node,
                                self.unit_system,
                                is_flashing,
                            )
                        })
                        .inner;
                }
                let merge_changed = show_coverage_comparisons(
                    ui,
                    &selection,
                    advanced,
                    &mut self.coverage_settings.merge_mode,
                );

                let previous_range = self.coverage_settings.range_m;
                let range_field = crate::app::units::distance_input(
                    ui,
                    self.unit_system,
                    &mut self.coverage_settings.range_m,
                    crate::app::units::COVERAGE_RANGE_M,
                    "Default evaluation radius around a site",
                    "Set how far to evaluate coverage around sites that use the default. Select a site to see its evaluation boundary on the map.",
                );
                let range_changed = self.coverage_settings.range_m != previous_range;
                let range_released =
                    range_field.drag_stopped() || (range_changed && !range_field.dragged());

                if range_changed {
                    self.mesh.config.coverage_range_m = self.coverage_settings.range_m;
                }

                if range_released {
                    coverage_changed = true;
                }

                let range_m = self.coverage_settings.range_m;
                let bounds_m = self
                    .coverage_reports
                    .map_cell_radius_bounds_m(self.coverage_run.active_coverage_version, range_m)
                    .unwrap_or_else(|| single_radio_hex_radius_bounds_m(range_m));
                let bounds = whole_hex_radius_bounds(self.unit_system, &bounds_m);
                let previous_resolution = self.coverage_settings.hex_resolution_m;
                if range_released && total_selected == 0 {
                    let radius = whole_hex_radius(self.unit_system, &bounds, previous_resolution);
                    self.coverage_settings.hex_resolution_m =
                        self.unit_system.meters_from_short_unit(f64::from(radius));
                }
                coverage_changed |= hex_radius_input(
                    ui,
                    self.unit_system,
                    &mut self.coverage_settings.hex_resolution_m,
                    bounds,
                );
                if !self.coverage_run.adaptive.published_ranges.is_empty()
                    && let Some(style) = self.coverage_display.visual_style
                    && (style.resolution_m - previous_resolution).abs() > 0.01
                {
                    ui.small(format!(
                        "Requested hex radius {} · Expanded map radius {}",
                        self.unit_system.height(previous_resolution),
                        self.unit_system.height(style.resolution_m),
                    ))
                    .on_hover_text("Expanded circles can require larger map hexes to fit the calculation budget. The requested radius is saved for future runs.");
                }
                if self.coverage_settings.hex_resolution_m != previous_resolution {
                    self.mesh.config.coverage_hex_resolution_m =
                        self.coverage_settings.hex_resolution_m;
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
                // Estimate one fresh solve with the default radius and available geodata.
                {
                    let (geometry, work) = single_site_coverage_work(
                        self.coverage_settings.range_m,
                        self.coverage_settings.hex_resolution_m,
                        self.coverage_settings.angular_resolution_deg,
                        self.coverage_settings.algorithm,
                    );
                    let benchmark_features = self.mesh.config.ambient_noise.atmospheric.is_none()
                        && self
                            .radio_settings
                            .propagation_settings
                            .itm_dsm
                            .local_surfaces
                            .is_empty();
                    let key = crate::coverage_eta::CoverageTimingKey {
                        algorithm: self.coverage_settings.algorithm,
                        model: self
                            .radio_settings
                            .propagation_settings
                            .model
                            .coverage_model(),
                        clutter: self.land_cover_config.enabled,
                        measured_surface: self.radio_settings.propagation_settings.model
                            == crate::engine::propagation::PropagationModel::ItmLongleyRice
                            && self
                                .radio_settings
                                .propagation_settings
                                .itm_dsm
                                .land_cover_blobs,
                    };
                    let estimate = if benchmark_features {
                        self.coverage_run.eta.estimate_calibrated_nodes(
                            key,
                            work,
                            &self.radio_settings.propagation_settings,
                            &[geometry],
                        )
                    } else {
                        self.coverage_run.eta.estimate(key, work)
                    };
                    let tooltip = "Estimated time to calculate coverage for one site using the default radius and current calculation settings, assuming required geodata is already available. A site with its own radius may take a different time. Downloads, data preparation and other activity can add time; reusing a saved coverage result can be faster.";
                    if let Some((seconds, measured)) = estimate {
                        let color = if seconds < 10.0 {
                            egui::Color32::from_rgb(58, 170, 76)
                        } else if seconds < 60.0 {
                            egui::Color32::from_rgb(220, 160, 35)
                        } else {
                            egui::Color32::from_rgb(220, 80, 70)
                        };
                        let basis = if measured {
                            "Based on measured calculation timings."
                        } else {
                            "A rough estimate; measured timings may not match these settings."
                        };
                        let tooltip = format!("{tooltip} {basis}");
                        ui.horizontal_wrapped(|ui| {
                            let (rect, response) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                            ui.painter().circle_filled(rect.center(), 4.0, color);
                            response.on_hover_text(&tooltip);
                            ui.add(egui::Label::new(egui::RichText::new(format!(
                                "One site: {}", crate::coverage_eta::format_coverage_eta(seconds)
                            )).color(color)).wrap_mode(egui::TextWrapMode::Extend))
                                .on_hover_text(&tooltip);
                            if advanced
                                && ui.add(egui::Button::new("Benchmark…").selected(self.show_performance_window).frame(true)).on_hover_text("Open the benchmark to improve calculation time estimates for Coverage and Site Finder.").clicked()
                            {
                                self.show_performance_window = !self.show_performance_window;
                            }
                        });
                        if advanced {
                            ui.small(format!("≈{} hexes per site", grouped_thousands(work.cells)))
                                .on_hover_text("Approximate number of coverage cells for one site at the default radius, including automatic grid limits. Sites with individual radius overrides can differ.");
                        }
                    }
                }

                if advanced {
                    egui::CollapsingHeader::new("Calculation options").show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Algorithm");
                    if ui
                        .radio_value(
                            &mut self.coverage_settings.algorithm,
                            CoverageAlgorithm::VertexGrid,
                            "Vertex Grid",
                        )
                        .on_hover_text("Sample a hexagonal grid for a continuous coverage map.")
                        .changed()
                    {
                        coverage_changed = true;
                    }
                    if ui
                        .radio_value(
                            &mut self.coverage_settings.algorithm,
                            CoverageAlgorithm::RadialSweep,
                            "Radial Sweep",
                        )
                        .on_hover_text("Cast outward rays for faster coverage estimates that can have gaps at long range.")
                        .changed()
                    {
                        coverage_changed = true;
                    }
                });

            if self.coverage_settings.algorithm == CoverageAlgorithm::RadialSweep {
                let previous = self.coverage_settings.angular_resolution_deg;
                let step = numeric_field(
                    ui,
                    "Angular step",
                    number_input(&mut self.coverage_settings.angular_resolution_deg, 0.1..=10.0, 0.1, "°"),
                    "Angular spacing between rays. Smaller steps calculate more paths.",
                );
                coverage_changed |= step.drag_stopped() || (!step.dragged() && self.coverage_settings.angular_resolution_deg != previous);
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
                        "{} · {:.3} MHz",
                        self.radio_settings.propagation_settings.model.label(),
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
                if ui.add(egui::Button::new("Frequency…").selected(self.radio_settings.show_network_frequency_window).frame(true)).on_hover_text("Show or hide the network-wide frequency setting used for link and coverage calculations.").clicked() { self.radio_settings.show_network_frequency_window = !self.radio_settings.show_network_frequency_window; }
                if ui.add(egui::Button::new("Clutter…").selected(self.layers.show_land_cover_settings).frame(true)).on_hover_text("Show or hide land-cover settings for RF propagation, independently of map-layer visibility.").clicked() { self.layers.show_land_cover_settings = !self.layers.show_land_cover_settings; }
                if ui.add(egui::Button::new("Thresholds…").selected(self.radio_settings.show_fade_margin_window).frame(true)).on_hover_text("Show or hide Fade Margin Settings for coverage colors and the visible-link threshold.").clicked() { self.radio_settings.show_fade_margin_window = !self.radio_settings.show_fade_margin_window; }
                if ui.add(egui::Button::new("Layer appearance…").selected(self.layers.show_layers_drawer).frame(true)).on_hover_text("Show or hide Layers for coverage opacity, blend, blur, small-cluster filtering, and patterns.").clicked() {
                    self.layers.show_layers_drawer = !self.layers.show_layers_drawer; self.save_map_settings();
                }
            });
                } else {
                    ui.small(format!(
                        "{:.3} MHz · Link threshold {:.1} dB",
                        self.mesh.frequency_mhz, self.global_snr_threshold
                    ));
                }
                if coverage_changed || merge_changed {
                    self.packet_delivery.hide_probability_overlay();
                    self.save_network();
                    if merge_changed && !coverage_changed {
                        self.trigger_coverage_for_comparison(ui.ctx());
                    } else {
                        self.trigger_coverage_for_selection(ui.ctx(), false);
                    }
                }
                ui.separator();
                self.show_coverage_results(ui, total_selected);
            },
        );
    }
    fn show_coverage_results(&mut self, ui: &mut egui::Ui, selected_sites: usize) {
        use crate::app::coverage_workspace::ActiveCoverageOverlay;

        ui.strong("Results");
        self.show_coverage_archive(ui);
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
        if self.coverage_run.request_preview && self.coverage_run.is_calculating_coverage {
            ui.label(format!(
                "Calculating drag preview · {} · {}",
                self.coverage_run.run_algorithm.label(),
                self.coverage_run.backend.label()
            ));
        } else if self.coverage_run.pending_coverage_request.is_some() {
            ui.label("Waiting for approval to prepare terrain.");
        } else if self.coverage_run.is_calculating_coverage {
            let phase = self
                .coverage_run
                .phases
                .active()
                .map_or("Preparing coverage", |(_, step)| step.phase.label());
            let scope = if self.coverage_settings.all_sites {
                "all eligible network radios"
            } else {
                "the selection"
            };
            ui.label(format!("{phase} for {scope}…"));
            if self.coverage_run.adaptive.expansions > 0 {
                ui.small("Adaptive Coverage Range is evaluating larger circles.");
            }
            if ui
                .button("Calculation Progress…")
                .on_hover_text(
                    "See terrain, solver, and map preparation progress, or stop the calculation.",
                )
                .clicked()
            {
                self.show_calculation_dialog = true;
            }
        } else if self.coverage_run.canceled {
            ui.label("Coverage calculation canceled.");
        } else if self.coverage_run.display_preview {
            ui.label(format!(
                "Drag preview · {} · {}",
                self.coverage_run.run_algorithm.label(),
                self.coverage_run.backend.label()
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
                && !self.coverage_display.cache.is_empty()
                && self.coverage_run.display_preview
                && !self.coverage_run.request_preview
                && !self.coverage_run.canceled
            {
                ui.small("The map still shows an earlier drag preview.");
            } else if overlay == ActiveCoverageOverlay::Rf
                && (!self.coverage_display.previous_coverage_cache.is_empty()
                    || (!self.coverage_display.cache.is_empty()
                        && self.coverage_display.cache_complete
                        && !self.coverage_run.display_preview))
            {
                ui.small("The map retains coverage from an earlier run.");
            }
            return;
        };

        ui.strong(run.scope());
        let expanded_sites = self.coverage_run.adaptive.published_ranges.len();
        if expanded_sites > 0 {
            ui.small(format!("Adaptive range expanded {expanded_sites} sites"))
                .on_hover_text("Select an expanded site and hover over its evaluation circle to compare the configured and evaluated distances.");
        }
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
            ui.small(format!(
                "Map cell radius {:.0} {}",
                self.unit_system.height_unit(run.grid_resolution_m),
                self.unit_system.short_unit(),
            ))
            .on_hover_text("Radius from the center of a cell to its corner on the completed map. A large coverage area can require larger cells to stay within the calculation limits.");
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
            self.layers.show_terrain_settings_window = true;
        }

        if self.coverage_display.population_rx.is_some() {
            ui.label("Estimated population · Sampling raster data…");
        } else if self.population_manager.is_loading_data() {
            ui.label("Estimated population · Loading raster data…");
        } else if let Some(pop) = self.coverage_display.population {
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
        free_space_row, grouped_thousands, show_population_bands, signal_band_row,
        single_site_coverage_work,
    };
    use crate::app::CoverageMergeMode;
    use crate::app::coverage_workspace::CoverageSelection;
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn coverage_displays_a_whole_cell_radius_inside_its_limits() {
        let units = super::UnitSystem::UsCustomary;
        let bounds_m = units.meters_from_short_unit(315.3)..=units.meters_from_short_unit(500.7);
        let bounds = super::whole_hex_radius_bounds(units, &bounds_m);
        assert_eq!(bounds, 316..=500);
        for (stored_ft, shown) in [(50.0, 316), (420.546, 421), (700.0, 500)] {
            let mut meters = units.meters_from_short_unit(stored_ft);
            let output = egui::Context::default().run_test_frame(egui::RawInput::default(), |ui| {
                super::hex_radius_input(ui, units, &mut meters, bounds.clone());
            });
            let labels: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.text()),
                    _ => None,
                })
                .collect();
            assert!(labels.contains(&"Hex radius"));
            assert!(
                labels.iter().any(|label| {
                    label.strip_suffix("ft").unwrap_or(label).trim().parse() == Ok(shown)
                }),
                "Expected {shown} ft in {labels:?}"
            );
            assert!(labels.contains(&"Finest · 316 ft"));
            assert!(labels.contains(&"Coarsest · 500 ft"));
        }
    }

    #[test]
    fn typing_hex_radius_commits_the_value_in_display_units() {
        let range_m = 3_000.0;
        let bounds_m = super::single_radio_hex_radius_bounds_m(range_m);
        let metric_bounds = super::whole_hex_radius_bounds(super::UnitSystem::Metric, &bounds_m);
        for (units, typed, expected_m) in [
            (super::UnitSystem::UsCustomary, "5000", 1_524.0),
            (super::UnitSystem::Metric, "1524", 1_524.0),
            (
                super::UnitSystem::Metric,
                "0.5",
                f64::from(*metric_bounds.start()),
            ),
            (
                super::UnitSystem::Metric,
                "3000",
                f64::from(*metric_bounds.end()),
            ),
        ] {
            let bounds = super::whole_hex_radius_bounds(units, &bounds_m);
            let ctx = egui::Context::default();
            let mut meters = 50.0;
            let mut frame = |events| {
                let mut changed = false;
                let output = ctx.run_test_frame(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ui| changed = super::hex_radius_input(ui, units, &mut meters, bounds.clone()),
                );
                (output, meters, changed)
            };
            frame(vec![]);
            let (output, initial, edited) = frame(vec![]);
            assert_eq!(initial, 50.0);
            assert!(!edited);
            let labels = output.shapes.iter().filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text()),
                _ => None,
            });
            assert!(labels.clone().any(|text| text.starts_with("Finest · ")));
            assert!(labels.clone().any(|text| text.starts_with("Coarsest · ")));
            let position = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => {
                        let label = text.galley.text();
                        label
                            .strip_suffix(units.short_unit())
                            .unwrap_or(label)
                            .trim()
                            .parse::<f64>()
                            .ok()
                            .map(|_| text.pos + text.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .expect("the hex radius value is visible");
            for pressed in [true, false] {
                frame(vec![
                    egui::Event::PointerMoved(position),
                    egui::Event::PointerButton {
                        pos: position,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]);
            }
            let (_, while_typing, typed_edit) = frame(vec![egui::Event::Text(typed.into())]);
            let (_, committed, commit_edit) = frame(vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]);
            assert!(
                (committed - expected_m).abs() < 1e-10,
                "{typed} {} committed as {committed} m",
                units.short_unit()
            );
            assert_eq!(while_typing, initial);
            assert!(!typed_edit);
            assert!(commit_edit);
        }
    }

    #[test]
    fn changing_evaluation_range_bounds_the_active_whole_radius() {
        let units = super::UnitSystem::Metric;
        let bounds = |range| {
            super::whole_hex_radius_bounds(units, &super::single_radio_hex_radius_bounds_m(range))
        };
        assert_eq!(super::whole_hex_radius(units, &bounds(250.0), 1.0), 1);
        assert_eq!(super::whole_hex_radius(units, &bounds(30_000.0), 1.0), 75);
        assert_eq!(super::whole_hex_radius(units, &bounds(250.0), 500.0), 176);
    }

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
        assert!(find_label(&closed, "TX 12.0 dBm").is_some());
        assert!(find_label(&closed, "TX Power").is_none());
        let header = find_label(&closed, "Edit test radio").unwrap();

        draw(pointer(header, true));
        let (changed, open) = draw(pointer(header, false));
        assert!(!changed);
        assert!(find_label(&open, "TX 12.0 dBm").is_none());
        assert!(find_label(&open, "TX Power").is_some());
        let reset = find_label(&open, "Reset to defaults").unwrap();

        draw(pointer(reset, true));
        assert!(draw(pointer(reset, false)).0);
        draw(pointer(header, true));
        let (changed, closed) = draw(pointer(header, false));
        assert!(!changed);
        assert!(find_label(&closed, "TX 22.0 dBm · RX -105.0 dBm").is_some());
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

    #[test]
    fn single_site_estimate_uses_default_radius_and_engine_grid_limit() {
        let (geometry, work) = single_site_coverage_work(
            500_000.0,
            1.0,
            1.0,
            crate::app::CoverageAlgorithm::VertexGrid,
        );
        assert_eq!(geometry.range_m, 500_000.0);
        assert_eq!(work.nodes, 1);
        assert_eq!(work.cells.round() as u64, 250_000);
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
