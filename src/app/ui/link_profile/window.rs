use super::heights::HeightActions;
use super::{InspectorTab, ProfileLegendInput, ProfileUiState, SurfaceLegendEntry};
use crate::app::{RidgeCastApp, link_profile_jobs::HeightProposal, units::UnitSystem};
use crate::link_profile::ProfileSnapshot;

#[derive(Default)]
pub(crate) struct ProfileWindowActions {
    pub close: bool,
    pub refresh: bool,
    pub cancel_preparation: bool,
    pub copy_csv: bool,
    pub copy_inputs: bool,
    pub open_guide: Option<egui::Id>,
    pub fit_path: bool,
    pub select_sample: Option<usize>,
    pub height: HeightActions,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProfileAccess {
    Editable,
    ViewOnlyNetwork,
    PriorResult,
}

pub(crate) fn weaker_direction(snapshot: &ProfileSnapshot) -> Option<usize> {
    match (&snapshot.budgets[0], &snapshot.budgets[1]) {
        (Ok(a), Ok(b)) => Some(usize::from(
            a.budget.fade_margin_db > b.budget.fade_margin_db,
        )),
        (Ok(_), Err(_)) => Some(0),
        (Err(_), Ok(_)) => Some(1),
        _ => None,
    }
}
fn panel(ui: &egui::Ui) -> egui::Frame {
    egui::Frame::group(ui.style())
        .fill(ui.visuals().faint_bg_color)
        .inner_margin(egui::Margin::symmetric(8, 6))
}

fn control_style(ui: &mut egui::Ui) {
    ui.spacing_mut().button_padding = egui::vec2(8., 4.);
    ui.spacing_mut().interact_size.y = 24.;
    let widgets = &mut ui.visuals_mut().widgets;
    widgets.inactive.bg_stroke = egui::Stroke::new(1., egui::Color32::from_gray(95));
    widgets.hovered.bg_stroke = egui::Stroke::new(1., egui::Color32::from_gray(180));
}
pub(crate) fn choice<T: PartialEq + Copy>(
    ui: &mut egui::Ui,
    current: &mut T,
    value: T,
    label: &str,
    hint: &str,
) {
    if ui
        .add(
            egui::Button::new(label)
                .selected(*current == value)
                .frame(true),
        )
        .on_hover_text(hint)
        .clicked()
    {
        *current = value;
    }
}

fn disclosure(ui: &mut egui::Ui, label: &str, hint: &str, body: impl FnOnce(&mut egui::Ui)) {
    let id = ui.make_persistent_id(label);
    let mut open = ui
        .ctx()
        .data_mut(|data| data.get_temp::<bool>(id).unwrap_or(false));
    if ui
        .button(format!("{} {label}", if open { "▾" } else { "▸" }))
        .on_hover_text(hint)
        .clicked()
    {
        open = !open;
        ui.ctx().data_mut(|data| data.insert_temp(id, open));
    }
    if open {
        ui.indent(id, body);
    }
}

fn value_row(ui: &mut egui::Ui, label: &str, value: impl Into<String>) {
    let value = value.into();
    ui.horizontal(|ui| {
        ui.label(label);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(egui::RichText::new(&value).strong()).wrap())
                .on_hover_text(&value);
        });
    });
}

fn receiver_label(value: &crate::link_profile::DirectionalBudget) -> &'static str {
    use crate::engine::ambient_noise::NoiseFloorSource;
    match value.noise.as_ref().map(|noise| noise.noise_floor_source) {
        Some(NoiseFloorSource::Modeled) => "Modeled noise",
        Some(NoiseFloorSource::MeasuredOverride) => "Measured noise",
        Some(NoiseFloorSource::ReceiverFallback) => "Receiver baseline",
        None => "Rated sensitivity",
    }
}

fn geometry_summary(ui: &mut egui::Ui, snapshot: &ProfileSnapshot) {
    ui.strong("Path clearance");
    let (ray, amber) = match snapshot.geometry.direct_ray_clear {
        Some(true) => ("Direct ray clear", false),
        Some(false) => ("Direct ray obstructed", true),
        None => ("Direct ray Unknown", true),
    };
    let color = if amber {
        super::mark_style(super::ProfileMark::LimitingObstruction).color
    } else {
        ui.visuals().text_color()
    };
    let target_met = snapshot
        .geometry
        .minimum_clearance_ratio
        .is_some_and(|r| r >= 0.6)
        && snapshot.geometry.direct_ray_clear == Some(true);
    let target_color = if target_met {
        ui.visuals().text_color()
    } else {
        super::mark_style(super::ProfileMark::LimitingObstruction).color
    };
    let target_text = match snapshot.geometry.minimum_clearance_ratio {
        Some(r) if r >= 0.6 && snapshot.geometry.direct_ray_clear == Some(true) => {
            "60% Fresnel target met"
        }
        Some(_) => "60% Fresnel target not met",
        None => "60% Fresnel target Unknown",
    };
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(color, ray);
        ui.weak("·");
        ui.colored_label(target_color, target_text)
            .on_hover_text(if crate::app::ui::interface_level::current().is_basic() {
                "This checks for clear space around the signal path. Terrain can weaken the signal even when the direct path is clear."
            } else {
                "Clearance describes path geometry. Check the predicted margins to assess whether the radio link can work."
            });
    });
}

fn margin_summary(ui: &mut egui::Ui, snapshot: &ProfileSnapshot, index: usize) {
    let direction_label = if index == 0 { "A → B" } else { "B → A" };
    ui.strong(format!("Predicted margin · {direction_label}"));
    match &snapshot.budgets[index] {
        Ok(value) => {
            let is_weaker = weaker_direction(snapshot) == Some(index);
            let hover = format!(
                "Predicted margin ({direction_label}): {:.1} dB\nReceived level: {:.1} dBm\n{}: {:.1} dBm{}",
                value.budget.fade_margin_db,
                value.budget.received_level_dbm,
                receiver_label(value),
                value.budget.reference_level_dbm,
                if is_weaker {
                    "\nWeaker available direction"
                } else {
                    ""
                }
            );
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(format!("{:.1} dB", value.budget.fade_margin_db))
                        .size(18.)
                        .strong(),
                )
                .on_hover_text(&hover);
                if is_weaker {
                    ui.small("· Weaker direction").on_hover_text(&hover);
                } else {
                    ui.small(format!("· {}", receiver_label(value)))
                        .on_hover_text(&hover);
                }
            });
        }
        Err(error) => {
            ui.label(egui::RichText::new("Unknown").size(18.).strong())
                .on_hover_text(error);
        }
    }
}

fn summary(ui: &mut egui::Ui, snapshot: &ProfileSnapshot) {
    if ui.available_width() >= 650. {
        ui.columns(3, |columns| {
            panel(&columns[0]).show(&mut columns[0], |ui| geometry_summary(ui, snapshot));
            for i in 0..2 {
                panel(&columns[i + 1])
                    .show(&mut columns[i + 1], |ui| margin_summary(ui, snapshot, i));
            }
        });
    } else {
        panel(ui).show(ui, |ui| geometry_summary(ui, snapshot));
        ui.columns(2, |columns| {
            for (i, column) in columns.iter_mut().enumerate() {
                panel(column).show(column, |ui| margin_summary(ui, snapshot, i));
            }
        });
    }
}

fn select_location(
    ui: &mut egui::Ui,
    state: &mut ProfileUiState,
    actions: &mut ProfileWindowActions,
    index: Option<usize>,
    label: &str,
    hint: &str,
) {
    if ui
        .add_enabled(index.is_some(), egui::Button::new(label))
        .on_hover_text(hint)
        .on_disabled_hover_text("This profile has no interior clearance sample for this check.")
        .clicked()
    {
        actions.select_sample = index;
        state.selected_sample = index;
        state.focus_sample = true;
    }
}

fn path_inspector(
    ui: &mut egui::Ui,
    snapshot: &ProfileSnapshot,
    state: &mut ProfileUiState,
    units: UnitSystem,
    actions: &mut ProfileWindowActions,
) {
    panel(ui).show(ui, |ui| {
        ui.strong("Clearance checks");
        if let Some(sample) = snapshot
            .geometry
            .limiting_gap_index
            .and_then(|i| snapshot.geometry.samples.get(i))
        {
            let gap = sample
                .fresnel60_gap_m
                .map(|g| super::annotations::primary_height(units, g))
                .unwrap_or_else(|| "Unknown".into());
            value_row(
                ui,
                "Minimum 60% gap",
                format!(
                    "{gap} ({})",
                    super::annotations::primary_distance(units, sample.distance_from_a_m)
                ),
            );
        } else {
            value_row(ui, "Minimum 60% gap", "Unknown");
        }
        select_location(
            ui,
            state,
            actions,
            snapshot.geometry.limiting_gap_index,
            "Go to limiting obstruction",
            "Select and frame the diamond: the smallest signed gap below the 60% Fresnel boundary.",
        );
        if let Some(sample) = snapshot
            .geometry
            .limiting_ratio_index
            .and_then(|i| snapshot.geometry.samples.get(i))
        {
            let ratio = sample
                .clearance_ratio
                .map(|r| format!("{:.0}%", r * 100.))
                .unwrap_or_else(|| "Unknown".into());
            value_row(
                ui,
                "Minimum clearance ratio",
                format!(
                    "{ratio} ({})",
                    super::annotations::primary_distance(units, sample.distance_from_a_m)
                ),
            );
        } else {
            value_row(ui, "Minimum clearance ratio", "Unknown");
        }
        select_location(
            ui,
            state,
            actions,
            snapshot.geometry.limiting_ratio_index,
            "Go to minimum ratio",
            "The minimum ratio can occur at a different sample from the diamond's minimum signed gap.",
        );
        if ui
            .button("Compare antenna heights")
            .on_hover_text(
                "Open Heights to search and review a proposal before applying it to the network.",
            )
            .clicked()
        {
            state.tab = InspectorTab::Heights;
        }
    });
    ui.add_space(4.);
    ui.strong("Radio budget");
    if snapshot.input.propagation.point_buildings.is_some() {
        ui.label(format!("Session estimate · {} OSM profile samples · © OpenStreetMap contributors",snapshot.evaluation.provenance.building_samples))
            .on_hover_text("Estimated roofs fill gaps in measured obstructions. Land cover controls attenuation. The network graph and coverage do not include this study layer.");
    }
    ui.horizontal(|ui| {
        for (i, label) in [(0, "A → B"), (1, "B → A")] {
            choice(
                ui,
                &mut state.budget_direction,
                i,
                label,
                "Inspect this direction's budget. Endpoint A remains at the left; height margin solving remains forward A to B.",
            );
        }
    });
    match &snapshot.budgets[state.budget_direction.min(1)] {
        Ok(value) => {
            value_row(
                ui,
                "Predicted margin",
                format!("{:.1} dB", value.budget.fade_margin_db),
            );
            disclosure(
                ui,
                "Budget breakdown",
                "Show EIRP, propagation loss, receive gain, received level and receiver reference for the selected direction.",
                |ui| {
                    value_row(
                        ui,
                        "EIRP toward receiver",
                        format!("{:.1} dBm", value.budget.eirp_toward_far_end_dbm),
                    );
                    if value.budget.calibration_db != 0. {
                        value_row(
                            ui,
                            "TX field calibration",
                            format!("{:+.2} dB", value.budget.calibration_db),
                        );
                    }
                    value_row(
                        ui,
                        "Path loss",
                        format!("{:.1} dB", value.budget.path_loss_db),
                    );
                    value_row(
                        ui,
                        "Receive gain",
                        format!("{:.1} dBi", value.budget.receive_gain_dbi),
                    );
                    value_row(
                        ui,
                        "Received level",
                        format!("{:.1} dBm", value.budget.received_level_dbm),
                    );
                    value_row(
                        ui,
                        receiver_label(value),
                        format!("{:.1} dBm", value.budget.reference_level_dbm),
                    );
                },
            );
        }
        Err(error) => {
            ui.label("Budget Unknown").on_hover_text(error);
        }
    }
    let [a, b] = &snapshot.geometry.endpoints;
    state.weather.show(
        ui,
        super::weather::Link {
            endpoints: [(a.node.lat, a.node.lon), (b.node.lat, b.node.lon)],
            mhz: snapshot.input.frequency_mhz,
            margin: snapshot.budgets[state.budget_direction.min(1)]
                .as_ref()
                .ok()
                .map(|v| v.budget.fade_margin_db),
            elevation: Some(snapshot.evaluation.geometric_ray_elevation_deg()),
        },
        crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Experimental),
    );
    disclosure(
        ui,
        "Endpoint installation",
        "Show both endpoint references, physical elevations and radio settings.",
        |ui| {
            let advanced =
                crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Advanced);
            for (i, end) in snapshot.geometry.endpoints.iter().enumerate() {
                ui.strong(format!(
                    "{} · {}",
                    if i == 0 { "A" } else { "B" },
                    end.node.name
                ))
                .on_hover_text(&end.node.name);
                if advanced {
                    ui.label(format!(
                        "Mounting: {} {}",
                        units.height(end.configured_height_m()),
                        super::annotations::reference_label(end.height_reference())
                    ));
                    for (label, value) in [
                        ("Ground elevation", end.ground_m),
                        ("Surface elevation", end.surface_m),
                        ("Antenna elevation", end.antenna_m),
                    ] {
                        value_row(ui, label, units.height(value));
                    }
                    ui.small(format!(
                        "TX {:.1} dBm · gain {:.1} dBi · loss {:.1} dB · azimuth {:.1}° · tilt {:.1}°",
                        end.node.tx_power_dbm,
                        end.node.antenna_gain_dbi,
                        end.node.system_loss_db,
                        end.node.antenna_azimuth_deg,
                        end.node.antenna_elevation_deg
                    ));
                } else {
                    ui.label(format!(
                        "Mounting: {}",
                        units.height(end.configured_height_m()),
                    ));
                    for (label, value) in [
                        ("Ground elevation", end.ground_m),
                        ("Antenna elevation", end.antenna_m),
                    ] {
                        value_row(ui, label, units.height(value));
                    }
                    ui.small(format!(
                        "TX {:.1} dBm · height {} · gain {:.1} dBi",
                        end.node.tx_power_dbm,
                        units.height(end.configured_height_m()),
                        end.node.antenna_gain_dbi
                    ));
                }
            }
        },
    );
    ui.separator();
    ui.strong("Selected point");
    if let Some(index) = state.selected_sample {
        super::plot::sample_details(ui, snapshot, index, units);
    } else {
        ui.small("Click the profile or choose a clearance location above to inspect a point.");
    }
    disclosure(
        ui,
        "Select exact sample",
        "Choose a retained sample by number using the keyboard or mouse.",
        |ui| {
            if !snapshot.geometry.samples.is_empty() {
                let mut selected = state.selected_sample.unwrap_or(0);
                if ui
                    .add(
                        crate::app::ui::drag_value(&mut selected)
                            .range(0..=snapshot.geometry.samples.len() - 1)
                            .prefix("Sample "),
                    )
                    .on_hover_text(
                        "Choose a retained path sample. This does not change the network.",
                    )
                    .changed()
                {
                    actions.select_sample = Some(selected);
                    state.selected_sample = Some(selected);
                }
            }
        },
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "Borrow independent inspector state and output actions without borrowing the app"
)]
fn inspector(
    ui: &mut egui::Ui,
    snapshot: &ProfileSnapshot,
    state: &mut ProfileUiState,
    solve: &mut crate::solve_height::SolveHeightState,
    proposal: Option<&HeightProposal>,
    access: ProfileAccess,
    units: UnitSystem,
    actions: &mut ProfileWindowActions,
    height: f32,
) {
    let top = ui.cursor().min.y;
    let advanced = crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Advanced);
    ui.horizontal_wrapped(|ui| {
        let tabs: Vec<_> = if advanced {
            vec![
                (InspectorTab::Path, "Path"),
                (InspectorTab::Heights, "Heights"),
                (InspectorTab::Inputs, "Inputs"),
            ]
        } else {
            vec![
                (InspectorTab::Path, "Path"),
                (InspectorTab::Heights, "Heights"),
            ]
        };
        for (tab, label) in tabs {
            choice(
                ui,
                &mut state.tab,
                tab,
                label,
                match tab {
                    InspectorTab::Path => "Inspect endpoint, direction and selected-sample values.",
                    InspectorTab::Heights => {
                        "Search and review mounting-height proposals before applying."
                    }
                    InspectorTab::Inputs => {
                        "Inspect frozen sources, model settings and receiver references."
                    }
                },
            );
        }
    });
    egui::ScrollArea::vertical().id_salt("link_profile_inspector").max_height((height - (ui.cursor().min.y - top)).max(80.)).auto_shrink([false,false]).show(ui,|ui|match state.tab {
        InspectorTab::Path=>path_inspector(ui,snapshot,state,units,actions),
        InspectorTab::Inputs=>super::inputs::show_inputs(ui,snapshot,units),
        InspectorTab::Heights=>{crate::app::ui::enabled_group(ui,access != ProfileAccess::PriorResult,"This profile belongs to an earlier result. Recalculate the current path to adjust heights.",|ui| {actions.height=super::heights::show_heights(ui,snapshot,solve,proposal,units,access == ProfileAccess::Editable);ui.checkbox(&mut state.preview,"Preview proposed geometry").on_hover_text("Overlay the proposed ray and 60% boundary while keeping the accepted current result faintly visible.");});}
    });
}
pub(crate) fn render_ready(
    ui: &mut egui::Ui,
    snapshot: &ProfileSnapshot,
    state: &mut ProfileUiState,
    solve: &mut crate::solve_height::SolveHeightState,
    proposal: Option<&HeightProposal>,
    access: ProfileAccess,
    units: UnitSystem,
) -> ProfileWindowActions {
    let mut actions = ProfileWindowActions::default();
    control_style(ui);
    let advanced = crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Advanced);
    ui.horizontal_wrapped(|ui| {
        ui.strong(format!(
            "{} · {:.3} MHz",
            super::annotations::primary_distance(units, snapshot.evaluation.distance_m),
            snapshot.evaluation.freq_mhz
        ))
        .on_hover_text(units.long_distance(snapshot.evaluation.distance_m));
        let provenance = &snapshot.evaluation.provenance;
        if advanced
            || provenance.modeled_global_obstruction_used
            || provenance.modeled_global_obstruction_missing
            || provenance.glo_surface_clutter_suppressed
        {
            ui.weak("·");
            ui.small(provenance.badge()).on_hover_text(
                "Reports which model and clutter inputs this link used. Missing modeled clutter inputs mean some locations lacked a usable surface paired with the selected ground. GLO surface clutter suppression avoids adding heights already in the terrain profile.",
            );
        }
        let surface_summary = super::inputs::surface_summary(&snapshot.evaluation.surface_status);
        if advanced || surface_summary.warning {
            let (badge_text, warning) =
                super::inputs::compact_surface_badge(&snapshot.evaluation.surface_status);
            let hover = format!(
                "{}\nProbe counts describe availability at sampled points, not survey confidence or an exact fraction of path length/area.",
                surface_summary.text
            );
            if warning {
                let badge_text = if advanced { badge_text } else { "LiDAR incomplete · estimated clutter".into() };
                ui.colored_label(
                    egui::Color32::from_rgb(244, 153, 66),
                    egui::RichText::new(badge_text).small(),
                )
                .on_hover_text(&hover);
            } else {
                ui.small(badge_text).on_hover_text(&hover);
            }
            if advanced && ui
                .small_button("Details")
                .on_hover_text(
                    "Open Inputs for retained sources, receiver references and preparation details.",
                )
                .clicked()
            {
                state.tab = InspectorTab::Inputs;
                state.inspector_open = true;
            }
        }
    });
    super::annotations::show_endpoint_captions(ui, &snapshot.geometry.endpoints, units);
    ui.add_space(3.);
    summary(ui, snapshot);
    ui.add_space(4.);
    ui.horizontal_wrapped(|ui| {
        ui.strong("Terrain profile");
        ui.menu_button("View…", |ui| {
            choice(ui, &mut state.flatten,false,"Straight ray / curved terrain","Draw the signal path straight and curve the terrain. Clearance and link results stay the same.");
            choice(ui, &mut state.flatten,true,"True terrain elevations / curved ray","Show terrain at its actual elevations and curve the signal path. Clearance and link results stay the same.");
            ui.checkbox(&mut state.true_scale,"Equal horizontal and vertical scale").on_hover_text(super::plot::TRUE_SCALE_TOOLTIP);
        }).response.on_hover_text("Change the drawing projection and scale without changing physical geometry or budgets.");
        actions.fit_path=ui.button("Fit path").on_hover_text("Reset pan and zoom to the complete retained path; double-click the plot also resets its view.").clicked();
        ui.checkbox(&mut state.inspector_open,"Inspector").on_hover_text(if advanced {
            "Show Path, Heights and Inputs while preserving the complete legend and endpoint labels."
        } else {
            "Show Path and Heights while preserving the complete legend and endpoint labels."
        });
    });
    let classes: Vec<_> = snapshot
        .surface_classes
        .iter()
        .map(|&class| SurfaceLegendEntry {
            class,
            label: if class == 0 {
                "Unknown".into()
            } else {
                crate::engine::landcover::LandCoverConfig::effective_class(class)
                    .label()
                    .into()
            },
            color: super::plot::surface_style(class),
        })
        .collect();
    let beams = super::plot::link_end_beams(
        &snapshot.input.source,
        &snapshot.input.target,
        &snapshot.evaluation,
    );
    let legend_input = ProfileLegendInput {
        endpoint_names: [&snapshot.input.source.name, &snapshot.input.target.name],
        surface_classes: &classes,
        beams_available: [beams[0].available(), beams[1].available()],
        has_proposal: proposal.is_some() && state.preview,
        has_selected_point: state.selected_sample.is_some(),
        has_limiting_obstruction: snapshot.geometry.limiting_gap_index.is_some(),
    };
    ui.separator();
    let drawer_id = ui.make_persistent_id((
        "legend_height",
        state.legend_open,
        state.landcover_colors,
        ui.available_width() as u32,
    ));
    let drawer_height = ui
        .ctx()
        .data_mut(|data| data.get_temp::<f32>(drawer_id))
        .unwrap_or(if state.legend_open { 200. } else { 64. });
    let height = (ui.available_height() - drawer_height - 8.).clamp(260., 900.);
    if !state.inspector_open {
        actions.select_sample =
            super::plot::show_plot(ui, snapshot, state, proposal, units, height);
    } else if ui.available_width() >= 900. {
        let divider_width = 6.0;
        let spacing = ui.spacing().item_spacing.x;
        let width = state
            .inspector_width
            .clamp(280., 420.)
            .min((ui.available_width() - 420. - divider_width - spacing * 2.0).max(280.));
        ui.horizontal_top(|ui| {
            let plot_width =
                (ui.available_width() - width - divider_width - spacing * 2.0).max(420.);
            ui.allocate_ui_with_layout(
                egui::vec2(plot_width, height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    actions.select_sample =
                        super::plot::show_plot(ui, snapshot, state, proposal, units, height);
                },
            );
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(divider_width, height), egui::Sense::drag());
            response
                .clone()
                .on_hover_text("Drag to resize the independently scrolling inspector.")
                .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
            ui.painter().vline(
                rect.center().x,
                rect.y_range(),
                egui::Stroke::new(1., ui.visuals().widgets.noninteractive.bg_stroke.color),
            );
            let grip_color = if response.hovered() || response.dragged() {
                ui.visuals().text_color()
            } else {
                ui.visuals().weak_text_color()
            };
            for offset in [-7., 0., 7.] {
                ui.painter()
                    .circle_filled(rect.center() + egui::vec2(0., offset), 1.3, grip_color);
            }
            if response.dragged() {
                state.inspector_width =
                    (state.inspector_width - response.drag_delta().x).clamp(280., 420.);
            }
            ui.allocate_ui_with_layout(
                egui::vec2(width, height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    inspector(
                        ui,
                        snapshot,
                        state,
                        solve,
                        proposal,
                        access,
                        units,
                        &mut actions,
                        height,
                    );
                },
            );
        });
    } else {
        let plot_height = (height * 0.55).max(160.);
        actions.select_sample =
            super::plot::show_plot(ui, snapshot, state, proposal, units, plot_height);
        inspector(
            ui,
            snapshot,
            state,
            solve,
            proposal,
            access,
            units,
            &mut actions,
            (height - plot_height - 8.).max(140.),
        );
    }
    let drawer = ui.vertical(|ui| {
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            if ui
                .button(format!(
                    "{} Legend & layers",
                    if state.legend_open { "▾" } else { "▸" }
                ))
                .on_hover_text(
                    "Expand or collapse the layer checkboxes. The key beside this button identifies the marks currently drawn.",
                )
                .clicked()
            {
                state.legend_open = !state.legend_open;
            }
            super::legend::show_active_key(
                ui,
                &legend_input,
                &state.layers,
                state.landcover_colors,
            );
        });
        if state.legend_open {
            panel(ui).show(ui, |ui| {
                super::legend::show_layer_controls(
                    ui,
                    &legend_input,
                    &mut state.layers,
                    &mut state.landcover_colors,
                );
            });
        }
    });
    ui.ctx()
        .data_mut(|data| data.insert_temp(drawer_id, drawer.response.rect.height()));
    actions
}
pub(crate) fn render_scrollable(
    ui: &mut egui::Ui,
    snapshot: &ProfileSnapshot,
    state: &mut ProfileUiState,
    solve: &mut crate::solve_height::SolveHeightState,
    proposal: Option<&HeightProposal>,
    access: ProfileAccess,
    units: UnitSystem,
) -> ProfileWindowActions {
    let area = egui::ScrollArea::vertical()
        .id_salt("link_profile_short_window")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            render_ready(ui, snapshot, state, solve, proposal, access, units)
        });
    area.inner
}

pub(crate) fn show_toolbar(
    ui: &mut egui::Ui,
    accepted: bool,
    export_busy: bool,
    running: bool,
) -> ProfileWindowActions {
    control_style(ui);
    let mut actions = ProfileWindowActions::default();
    ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), ui.spacing().interact_size.y), egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true), |ui| {
        actions.close = ui.button("Close").on_hover_text("Close Link Profile, cancel its preparation/search and dismiss its guide.").clicked();
        let guide = ui.button("Guide").on_hover_text("Open the Link Profile Companion Guide, which covers directional budgets, clearance, data sources and height proposals.");
        if guide.clicked() { actions.open_guide=Some(guide.id); }
        ui.menu_button("Export…", |ui| {
            let unavailable = if export_busy { "Wait for the current clipboard copy to finish." } else { "Wait for the first profile calculation to complete." };
            actions.copy_csv = ui.add_enabled(accepted && !export_busy, egui::Button::new("Copy profile CSV"))
                .on_hover_text("Copy profile samples as a CSV table you can paste into a spreadsheet. Ground and surface heights are in metres. The drawn_ground_m column gives the ground height displayed on the chart.")
                .on_disabled_hover_text(unavailable).clicked();
            actions.copy_inputs = ui.add_enabled(accepted && !export_busy, egui::Button::new("Copy frozen inputs"))
                .on_hover_text("Copy the saved radio settings, terrain sources, and calculation settings for this profile as text. Paste them alongside the chart to record how it was made.")
                .on_disabled_hover_text(unavailable).clicked();
            if !accepted { ui.small("Available after a profile has completed."); }
        }).response.on_hover_text("Copy the profile samples or the settings used to prepare the chart.");
        if running {
            actions.cancel_preparation=ui.button("Cancel preparation").on_hover_text("Stop preparing the new profile.").clicked();
        } else {
            actions.refresh=ui.button("Refresh profile").on_hover_text("Recalculate this profile using the current radio and data settings.").clicked();
        }
    });
    actions
}

impl RidgeCastApp {
    pub(crate) fn show_link_profile_workbench(&mut self, ui: &mut egui::Ui) {
        crate::app::ui::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::LinkProfile),
            || {
                let advanced =
                    crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                if !advanced && self.profile.ui.tab == InspectorTab::Inputs {
                    self.profile.ui.tab = InspectorTab::Path;
                }
                if self.link_inspection.evaluate_link.is_none() {
                    self.profile.ui.interference = Default::default();
                    self.profile.cancel_height_proposal();
                    self.profile.job = None;
                    self.profile.snapshot = None;
                    self.profile.accepted_token = None;
                    self.profile
                        .ui
                        .guide
                        .sync(false, self.profile.settings.guide_auto_show);
                    return;
                }
                self.invalidate_stale_height_solve();
                self.profile
                    .ui
                    .guide
                    .sync(true, self.profile.settings.guide_auto_show);
                let Some((source_id, target_id, _)) = self.link_inspection.evaluate_link.as_ref()
                else {
                    return;
                };
                let (source_id, target_id) = (*source_id, *target_id);
                let snapshot =
                    self.profile.snapshot.clone().filter(|s| {
                        s.input.source.id == source_id && s.input.target.id == target_id
                    });
                let proposal = self.profile.height_proposal.clone();
                let running = self.profile.job.as_ref().is_some_and(|j| !j.is_finished());
                let current = self.point_profile_identity(source_id, target_id);
                let read_only = running
                    || current.as_ref() != self.profile.identity.as_ref()
                    || self.profile.accepted_token.as_ref().is_none_or(|t| {
                        t.generation != self.profile.generation
                            || Some(&t.identity) != current.as_ref()
                    });
                let access = if read_only {
                    ProfileAccess::PriorResult
                } else if self.can_edit_shared_nodes() {
                    ProfileAccess::Editable
                } else {
                    ProfileAccess::ViewOnlyNetwork
                };
                if self.profile.export_rx.is_some() || self.profile.solve_height_state.running {
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(50));
                }
                let screen = ui.ctx().content_rect();
                let max = (screen.size() - egui::vec2(20., 20.)).max(egui::vec2(100., 100.));
                let mut actions = ProfileWindowActions::default();
                let in_scene = self.map_3d.active();
                let default_size = if in_scene {
                    (screen.size() * egui::vec2(0.46, 0.52))
                        .min(egui::vec2(860., 560.))
                        .max(egui::vec2(260., 180.))
                        .min(max)
                } else {
                    egui::vec2(1100., 760.).min(max)
                };
                let default_pos = if in_scene {
                    screen.right_bottom() - default_size - egui::vec2(12., 12.)
                } else {
                    egui::pos2(
                        (screen.left() + 16.0)
                            .min(screen.right() - default_size.x)
                            .max(screen.left()),
                        (screen.top() + 16.0)
                            .min(screen.bottom() - default_size.y)
                            .max(screen.top()),
                    )
                };
                let mut is_open = true;
                let window = egui::Window::new("Link Profile")
            .id(egui::Id::new(if in_scene { "link_profile_3d" } else { "link_profile" }))
            .open(&mut is_open)
            .collapsible(false)
            .default_pos(default_pos)
            .default_size(default_size)
            .min_size(egui::vec2(260., 180.).min(max))
            .max_size(max)
            .constrain_to(screen)
            .resizable(true)
            .show(ui.ctx(), |ui| {
            actions = show_toolbar(ui,snapshot.is_some(),self.profile.export_rx.is_some(),running);
            if snapshot.is_some() {
                ui.horizontal_wrapped(|ui| {
                    self.show_profile_scene_action(ui);
                    if crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Experimental) && ui.add_enabled(!read_only,egui::Button::new("Interference"))
                        .on_hover_text("Compare signal and noise with named co-channel transmitters at one receiver.")
                        .on_disabled_hover_text("Refresh the current profile before studying interference.")
                        .clicked(){
                        self.profile.ui.interference.open=true;
                    }
                    if in_scene {
                        ui.weak("Profile calculation").on_hover_text("These values come from the accepted profile evaluation and its retained inputs. Directed Link reports the stored network calculation.");
                    }
                });
            }
            if snapshot.is_none() || running || read_only {
            ui.horizontal_wrapped(|ui| {
                if running {ui.spinner();}
                ui.label(&self.profile.status).on_hover_text("Availability counts probes, not confidence or an exact fraction of path length. Accepted results require an explicit refresh to use background cache arrivals.");
                if advanced && snapshot.is_some()&&ui.button("Details").on_hover_text("Open Inputs for retained source, noise and preparation details.").clicked(){self.profile.ui.tab=InspectorTab::Inputs;self.profile.ui.inspector_open=true;}
            });
            }
            if !self.profile.export_status.is_empty(){ui.small(&self.profile.export_status);}
            if let Some(snapshot)=snapshot.as_ref() {
                if read_only{ui.colored_label(egui::Color32::from_rgb(244,153,66),"Prior result — retained inputs; solving and applying disabled");}
                let ready=render_scrollable(ui,snapshot,&mut self.profile.ui,&mut self.profile.solve_height_state,proposal.as_deref(),access,self.unit_system);
                actions.fit_path=ready.fit_path;actions.select_sample=ready.select_sample;actions.height=ready.height;
            }else{ui.label(if running{"Preparing a coherent terrain, geometry and radio result…"}else{"No accepted profile. Refresh to retry or close this tool."});}
        });
                let parent_rect = window.map(|w| w.response.rect);
                self.show_profile_interference(
                    ui.ctx(),
                    crate::app::ui::interface_level::shows(
                        crate::app::InterfaceLevel::Experimental,
                    ) && !read_only
                        && is_open
                        && !actions.close
                        && !actions.refresh
                        && !actions.height.apply
                        && snapshot.is_some(),
                );
                if actions.close || !is_open {
                    self.cancel_link_profile();
                    self.profile.cancel_height_proposal();
                    self.link_inspection.evaluate_link = None;
                    self.profile.snapshot = None;
                    self.profile.accepted_token = None;
                    self.profile.identity = None;
                    self.profile.job = None;
                }
                if actions.cancel_preparation {
                    self.cancel_link_profile();
                    self.profile.cancel_height_proposal();
                }
                if actions.refresh {
                    self.profile.job = None;
                    self.request_link_profile(source_id, target_id);
                }
                if actions.fit_path {
                    self.profile.ui.fit_requested = true;
                }
                if let Some(index) = actions.select_sample {
                    self.profile.ui.selected_sample = Some(index);
                }
                self.invalidate_stale_height_solve();
                if actions.height.cancel {
                    self.profile.cancel_height_proposal();
                    self.profile.solve_height_state.search_status =
                        Some("Height search canceled.".into());
                }
                if actions.height.solve {
                    self.start_solve_height(source_id, target_id);
                }
                if actions.height.apply
                    && let Some(p) = self.profile.height_proposal.clone()
                {
                    self.apply_solved_heights(
                        ui.ctx(),
                        source_id,
                        target_id,
                        p.result.source_height_m,
                        p.result.target_height_m,
                        p.request.params.endpoints,
                    );
                }
                if actions.copy_csv {
                    self.profile.start_link_profile_export(
                        crate::app::link_profile_jobs::ProfileCopyFormat::Csv,
                    );
                } else if actions.copy_inputs {
                    self.profile.start_link_profile_export(
                        crate::app::link_profile_jobs::ProfileCopyFormat::Inputs,
                    );
                }
                if let Some(opener) = actions.open_guide {
                    self.profile.ui.guide.reopen(Some(opener));
                }
                self.profile.ui.guide.sync(
                    self.link_inspection.evaluate_link.is_some(),
                    self.profile.settings.guide_auto_show,
                );
                let response = self.profile.ui.guide.show(
                    ui.ctx(),
                    parent_rect,
                    &super::guide::LINK_PROFILE_GUIDE,
                    &mut self.profile.settings.guide_auto_show,
                );
                if response.auto_show_changed {
                    self.save_link_profile_settings();
                }
                if let Some(route) = response.documentation_route {
                    crate::app::file_commands::spawn_open_documentation(route);
                }
            },
        );
    }
}
