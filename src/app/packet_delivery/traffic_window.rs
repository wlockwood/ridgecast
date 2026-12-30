//! Docked Traffic Simulation controls. The application map remains available
//! beside or above this panel throughout setup, results, and replay.
use super::{
    PacketDeliveryState, PacketMapInteraction,
    reports::Study,
    simulation::{
        MAX_ENTRIES, MAX_RADIOS, Override, ProjectRun, RadioEnvironment, SimulationDraft,
        SimulationState, modem_differences, participant, role_name, roles_for_firmware,
    },
};
use crate::{
    app::{
        RidgeCastApp,
        ui::{
            drag_value,
            tool_guides::{self, ToolGuide},
        },
    },
    graph::{
        models::{NodeId, NodeProfile},
        routing::MeshNetwork,
    },
};
use ridgecast_engine::simulation::{
    profiles::Firmware,
    scenario::{CompanionRetry, Limits},
};
use std::sync::Arc;

mod results;

pub(super) enum Action {
    Run,
    Watch,
    Probability,
    Close,
}

impl RidgeCastApp {
    pub(crate) fn show_traffic_panel(&mut self, ui: &mut egui::Ui) {
        self.refresh_traffic_rf();
        let project = self
            .current_network_path
            .as_ref()
            .and_then(|path| path.file_stem())
            .and_then(|name| name.to_str())
            .unwrap_or("Open network")
            .to_owned();
        let action = show_panel(ui, &mut self.packet_delivery, &self.mesh, &project);
        self.refresh_traffic_rf();
        self.packet_delivery.map_interaction = self.packet_delivery.active_map_interaction();
        if self.packet_delivery.map_interaction != PacketMapInteraction::None {
            self.site_scan.site_workbench.picking_targets = false;
        }
        match action {
            Some(Action::Run | Action::Watch) => {
                let draft = self.packet_delivery.simulation.draft.clone();
                let mesh = if draft.alternative.is_some() {
                    self.mesh.clone()
                } else {
                    self.mesh.analysis_source_snapshot()
                };
                let input = ProjectRun {
                    mesh,
                    draft,
                    name: project,
                    baseline: self.packet_delivery.simulation.baseline.clone(),
                    environment: RadioEnvironment {
                        terrain: Arc::clone(&self.terrain_manager),
                        land_cover: Arc::clone(&self.land_cover_manager),
                        population: Arc::clone(&self.population_manager),
                        cover: self.land_cover_config.clone(),
                        propagation: self.radio_settings.propagation_settings.clone(),
                    },
                };
                if matches!(action, Some(Action::Watch)) {
                    self.packet_delivery.simulation.launch_live(ui.ctx(), input);
                } else {
                    self.packet_delivery.simulation.launch(ui.ctx(), input);
                }
            }
            Some(Action::Probability) => self.open_packet_delivery_window(),
            Some(Action::Close) => {
                if self.packet_delivery.simulation.live.is_some() {
                    self.packet_delivery.simulation.stop();
                }
                self.packet_delivery.open = false;
                self.packet_delivery.simulation.active = false;
                self.packet_delivery.map_interaction = PacketMapInteraction::None;
            }
            None => {}
        }
    }

    fn refresh_traffic_rf(&mut self) {
        let sim = &mut self.packet_delivery.simulation;
        sim.rf_changed = sim
            .visible
            .as_ref()
            .and_then(|study| study.local.as_ref())
            .and_then(|local| local.cases.get(sim.cursor.variant))
            .and_then(|case| case.medium.settings())
            .is_some_and(|settings| {
                settings.propagation != self.radio_settings.propagation_settings
                    || settings.land_cover != self.land_cover_config
                    || settings.terrain_configuration
                        != self.terrain_manager.configuration_revision()
                    || settings.worldcover_configuration
                        != self.land_cover_manager.worldcover_configuration_revision()
                    || settings.scene_deletion_revision
                        != self.terrain_manager.scene_deletion_revision()
            });
    }
}

pub(super) fn show_panel(
    ui: &mut egui::Ui,
    state: &mut PacketDeliveryState,
    mesh: &MeshNetwork,
    project: &str,
) -> Option<Action> {
    let style = ui.style_mut();
    for (text, size) in [
        (egui::TextStyle::Body, 14.),
        (egui::TextStyle::Button, 14.),
        (egui::TextStyle::Heading, 17.),
        (egui::TextStyle::Small, 12.),
    ] {
        style
            .text_styles
            .insert(text, egui::FontId::proportional(size));
    }
    style.spacing.interact_size.y = 23.;
    style.spacing.item_spacing = egui::vec2(7., 5.);
    let visuals = &mut style.visuals;
    if visuals.dark_mode {
        visuals.weak_text_color = Some(egui::Color32::from_rgb(169, 186, 201));
        visuals.warn_fg_color = egui::Color32::from_rgb(255, 200, 126);
        visuals.widgets.noninteractive.fg_stroke.color = egui::Color32::from_rgb(227, 236, 244);
        visuals.widgets.inactive.fg_stroke.color = egui::Color32::from_rgb(213, 227, 238);
        visuals.widgets.active.fg_stroke.color = egui::Color32::WHITE;
        visuals.widgets.hovered.fg_stroke.color = egui::Color32::WHITE;
    }
    let mut action = None;
    let sim = &mut state.simulation;
    let working = sim.cancel.is_some() || sim.file.is_some();
    let study = sim.history.clone().or_else(|| sim.visible.clone());
    let mut history = sim.history.is_some();
    let mut nodes = if mesh.node_count() <= MAX_ENTRIES {
        mesh.nodes()
            .filter(|node| participant(node))
            .take(MAX_RADIOS + 1)
            .collect::<Vec<_>>()
    } else {
        vec![]
    };
    nodes.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    let too_many = mesh.node_count() > MAX_ENTRIES || nodes.len() > MAX_RADIOS;

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Traffic simulation").strong().size(20.));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .button("×")
                .on_hover_text("Close Traffic Simulation. The current study remains available.")
                .clicked()
            {
                sim.cursor.stop_playback();
                action = Some(Action::Close);
            }
            tool_guides::panel_button(ui, ToolGuide::TrafficSimulation);
            ui.menu_button("Study", |ui| {
                if ui
                    .button("Packet Delivery analysis")
                    .on_hover_text("Open the one-way delivery probability workbench.")
                    .clicked()
                {
                    sim.cursor.stop_playback();
                    action = Some(Action::Probability);
                    ui.close();
                }
                if ui
                    .add_enabled(
                        !working && !history && study.is_some(),
                        egui::Button::new("Export study…"),
                    )
                    .on_hover_text("Save a JSON report with numbered radio aliases.")
                    .on_disabled_hover_text(current_study_help(working, history))
                    .clicked()
                {
                    sim.file_dialog(ui.ctx(), study.clone());
                    ui.close();
                }
                if ui
                    .add_enabled(!working, egui::Button::new("Open historical study…"))
                    .on_hover_text("Read a previously exported study.")
                    .on_disabled_hover_text(JOB_HELP)
                    .clicked()
                {
                    sim.file_dialog(ui.ctx(), None);
                    ui.close();
                }
                if ui
                    .add_enabled(
                        !working && !history && study.is_some(),
                        egui::Button::new("Rerun saved inputs"),
                    )
                    .on_hover_text(
                        "Repeat the current study with its original inputs. Keep your Setup edits.",
                    )
                    .on_disabled_hover_text(current_study_help(working, history))
                    .clicked()
                {
                    if let Some(study) = &study {
                        sim.rerun(ui.ctx(), study);
                    }
                    ui.close();
                }
            })
            .response
            .on_hover_text("Open, export or rerun a study, or switch to Packet Delivery.");
        });
    });
    ui.weak("Experimental: not checked against real radio traffic.");
    if history {
        ui.horizontal_wrapped(|ui| {
            ui.strong("Historical report");
            ui.weak("Read-only · Unverified file");
            if ui
                .button("Back to current study")
                .on_hover_text("Close the historical report and return to your current study.")
                .clicked()
            {
                let old = sim.history.take();
                rayon::spawn(move || drop(old));
                sim.reset_replay();
            }
        });
    } else if sim.live.is_none() {
        ui.horizontal(|ui| {
            if ui
                .add(egui::Button::selectable(!sim.results, "Setup").min_size(egui::vec2(76., 25.)))
                .on_hover_text("Choose the network radios, traffic and model assumptions.")
                .clicked()
            {
                sim.cursor.stop_playback();
                sim.results = false;
            }
            if ui
                .add_enabled(
                    study.is_some(),
                    egui::Button::selectable(sim.results, "Results").min_size(egui::vec2(76., 25.)),
                )
                .on_hover_text("Inspect the most recent completed study.")
                .on_disabled_hover_text("Run a study to see results.")
                .clicked()
            {
                sim.results = true;
                state.map_interaction = PacketMapInteraction::None;
            }
        });
    }
    // The selected study belongs to the view captured at the start of this frame.
    history = history || sim.history.is_some();
    let showing_results = sim.results || history;
    let mut issues = if showing_results {
        vec![]
    } else {
        sim.draft.timing_issues()
    };
    if !showing_results {
        if mesh.node_count() > MAX_ENTRIES {
            issues.push(format!("Traffic Simulation supports projects with up to {MAX_ENTRIES} entries and {MAX_RADIOS} enabled radios."));
        } else if sim.draft.alternative.is_none() {
            issues.extend(sim.draft.network_issues(mesh, &nodes));
        } else if sim.draft.firmware.is_none() {
            issues.push("Choose a firmware model for the saved alternative.".into());
        }
    }
    let mismatches = if !showing_results && !too_many {
        sim.baseline.as_ref().map_or_else(Vec::new, |base| {
            sim.draft
                .comparison_differences(&base.project, &sim.draft.radios(mesh, &nodes))
        })
    } else {
        vec![]
    };
    let can_run = issues.is_empty() && mismatches.is_empty();
    let status = sim.progress_label().or_else(|| {
        if sim.replay_job.is_some() {
            Some("Collecting events for this message…".into())
        } else if sim.live.is_none() {
            sim.status.lines().next().map(str::to_owned)
        } else {
            None
        }
    });
    egui::Panel::bottom(ui.id().with(("traffic_actions", status.is_some())))
        .min_size(if status.is_some() { 61. } else { 38. })
        .show(ui, |ui| {
        if let Some(status) = &status {
            ui.add(egui::Label::new(status).truncate()).on_hover_text(status);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if working || sim.replay_job.is_some() {
                if ui
                    .button("Stop")
                    .on_hover_text("Cancel the current job and keep the previous completed study.")
                    .clicked()
                {
                    sim.stop();
                    sim.status = "Stopped. Previous completed study retained.".into();
                }
            } else if !showing_results {
                let label = if sim.baseline.is_some() {
                    "Run comparison"
                } else {
                    "Run trials"
                };
                if ui
                    .add_enabled(can_run, primary(label))
                    .on_hover_text("Measure delivery and collisions across the selected number of trials.")
                    .on_disabled_hover_text(issues.first().map_or(
                        "Restore the mismatched traffic settings or unpin the baseline.",
                        String::as_str,
                    ))
                    .clicked()
                {
                    action = Some(Action::Run);
                    state.map_interaction = PacketMapInteraction::None;
                }
                if ui.add_enabled(can_run && sim.baseline.is_none() && sim.draft.alternative.is_none(), egui::Button::new("Watch live"))
                    .on_hover_text("Watch one run on the map as the simulated packets propagate.")
                    .on_disabled_hover_text("Choose the open network, complete setup and unpin the baseline to watch it live.")
                    .clicked() {
                    action = Some(Action::Watch);
                    state.map_interaction = PacketMapInteraction::None;
                }
            } else if !history {
                if ui
                    .add(primary("Edit traffic"))
                    .on_hover_text("Return to the traffic setup. Keep the completed results.")
                    .clicked()
                {
                    sim.cursor.stop_playback();
                    sim.results = false;
                }
                if let Some(study) = &study {
                    let case = study
                        .local
                        .as_ref()
                        .and_then(|local| local.cases.get(sim.cursor.variant));
                    let new_baseline = case.filter(|case| {
                        sim.baseline
                            .as_ref()
                            .is_none_or(|base| !Arc::ptr_eq(base, case))
                    });
                    if let Some(case) = new_baseline {
                        let label = if sim.baseline.is_some() {
                            "Use this run as baseline"
                        } else {
                            "Compare a change"
                        };
                        if ui
                            .button(label)
                            .on_hover_text(
                                "Pin the displayed run as the baseline. Keep current setup edits.",
                            )
                            .clicked()
                        {
                            sim.baseline = Some(Arc::clone(case));
                            sim.cursor.stop_playback();
                            sim.results = false;
                        }
                    }
                }
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                if !working && !showing_results {
                    ui.label("Trials");
                    ui.add(drag_value(&mut sim.draft.trials).range(1..=super::simulation::MAX_TRIALS))
                        .setup_help("Number of seeds used by Run trials. Watch live runs once.");
                }
            });
        });
    });
    ui.add_space(4.);
    egui::ScrollArea::vertical()
        .id_salt((
            "traffic_body",
            showing_results,
            history,
            sim.live.is_some(),
            study.as_ref().map(|study| study.trials.is_empty()),
        ))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if let Some(live) = &mut sim.live {
                live.show(ui, mesh);
                return;
            }
            if showing_results {
                if let Some(study) = study.as_deref() {
                    results::show(ui, sim, study, mesh, history);
                }
                return;
            }
            ui.strong(project);
            ui.weak(if too_many {
                "Project exceeds the current study limit.".to_owned()
            } else {
                format!(
                    "{} radios · {} MHz project carrier",
                    nodes.len(),
                    mesh.frequency_mhz
                )
            });
            if let [first, other @ ..] = issues.as_slice() {
                ui.colored_label(ui.visuals().warn_fg_color, first);
                if !other.is_empty() {
                    ui.collapsing("Other setup issues", |ui| {
                        for issue in other {
                            ui.colored_label(ui.visuals().warn_fg_color, issue);
                        }
                    })
                    .header_response
                    .on_hover_text("Review all remaining setup validation messages.");
                }
            }
            if sim.status.lines().nth(1).is_some() {
                ui.collapsing("Study status details", |ui| {
                    ui.label(&sim.status);
                })
                .header_response
                .on_hover_text("Read all details returned by the worker.");
            }
            ui.add_space(6.);
            if too_many {
                return;
            }
            ui.add_enabled_ui(!working, |ui| {
                let setup = &mut sim.draft;
                firmware_picker(ui, setup);
                if ui.available_width() >= 570. {
                    ui.columns(2, |columns| {
                        endpoints(&mut columns[0], setup, &mut state.map_interaction, &nodes);
                        workload(&mut columns[1], setup, &nodes);
                    });
                } else {
                    endpoints(ui, setup, &mut state.map_interaction, &nodes);
                    ui.separator();
                    workload(ui, setup, &nodes);
                }
                ui.separator();
                model(ui, setup, mesh, &nodes);
                if sim.baseline.is_some() || !mesh.config.alternatives.is_empty() {
                    comparison(ui, sim, mesh, &nodes, &mismatches);
                }
            });
        });
    action
}

fn primary(text: &str) -> egui::Button<'_> {
    egui::Button::new(
        egui::RichText::new(text)
            .strong()
            .color(egui::Color32::from_rgb(15, 38, 49)),
    )
    .fill(egui::Color32::from_rgb(118, 220, 245))
    .min_size(egui::vec2(122., 30.))
}

const JOB_HELP: &str = "A study or file job is running. Wait for it to finish or choose Stop.";

fn current_study_help(working: bool, history: bool) -> &'static str {
    if working {
        JOB_HELP
    } else if history {
        "This report is read-only. Choose Back to current study to use your own results."
    } else {
        "Complete a simulation to use this action."
    }
}

trait SetupHelp {
    fn setup_help(self, text: impl Into<egui::WidgetText>) -> Self;
}

impl SetupHelp for egui::Response {
    fn setup_help(self, text: impl Into<egui::WidgetText>) -> Self {
        self.on_hover_text(text).on_disabled_hover_text(JOB_HELP)
    }
}

fn node_name(node: &NodeProfile) -> String {
    if node.name.is_empty() {
        format!("Radio #{}", node.id)
    } else {
        node.name.clone()
    }
}

fn endpoint_picker(
    ui: &mut egui::Ui,
    nodes: &[&NodeProfile],
    value: &mut Option<NodeId>,
    interaction: &mut PacketMapInteraction,
    sender: bool,
) {
    let name = value
        .and_then(|id| nodes.iter().find(|n| n.id == id).map(|n| node_name(n)))
        .unwrap_or_else(|| {
            if sender {
                "Choose sending radio".into()
            } else {
                "Choose receiving radio".into()
            }
        });
    let mode = if sender {
        PacketMapInteraction::PickTrafficSender
    } else {
        PacketMapInteraction::PickTrafficRecipient
    };
    let picking = *interaction == mode;
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(
            if sender {
                egui::Color32::from_rgb(101, 209, 237)
            } else {
                egui::Color32::from_rgb(107, 210, 177)
            },
            if sender { "A" } else { "B" },
        );
        ui.strong(if sender { "From" } else { "To" });
    });
    ui.horizontal(|ui| {
        let width = (ui.available_width() - 62.).max(100.);
        egui::ComboBox::from_id_salt(("traffic_endpoint", sender))
            .width(width)
            .selected_text(name)
            .show_ui(ui, |ui| {
                for node in nodes {
                    ui.selectable_value(value, Some(node.id), node_name(node))
                        .setup_help(format!(
                            "Use this {} as a message endpoint.",
                            node.node_type.label().to_lowercase()
                        ));
                }
            })
            .response
            .setup_help("Choose an enabled radio in the open project.");
        if ui
            .add(crate::app::ui::selection_button(picking, "Map"))
            .setup_help("Pick an enabled radio on the map. Escape cancels.")
            .clicked()
        {
            *interaction = if picking {
                PacketMapInteraction::None
            } else {
                mode
            };
        }
    });
    if picking {
        ui.label(if sender {
            "Pick a sender on the map · Esc cancels"
        } else {
            "Pick a recipient on the map · Esc cancels"
        });
    }
}

fn endpoints(
    ui: &mut egui::Ui,
    draft: &mut SimulationDraft,
    interaction: &mut PacketMapInteraction,
    nodes: &[&NodeProfile],
) {
    ui.horizontal_wrapped(|ui| {
        ui.heading("Message endpoints");
        if draft.senders.len() == 1
            && let Some(target) = draft.target
            && ui
                .small_button("Swap")
                .setup_help("Switch the sending and receiving radios.")
                .clicked()
        {
            draft.target = draft.senders.first().copied();
            draft.senders.clear();
            draft.senders.insert(target);
        }
    });
    let previous = draft.senders.first().copied();
    let mut sender = previous;
    endpoint_picker(ui, nodes, &mut sender, interaction, true);
    if let Some(id) = sender
        && previous != sender
    {
        draft.set_endpoint(true, id);
    }
    if draft.senders.len() > 1 {
        ui.weak(format!(
            "{} senders · {}",
            draft.senders.len(),
            if draft.jitter_ms == 0 {
                "start together"
            } else {
                "start times vary by seed"
            },
        ));
    }
    ui.add_space(4.);
    endpoint_picker(ui, nodes, &mut draft.target, interaction, false);
    ui.collapsing("Multiple senders", |ui| {
        egui::ScrollArea::vertical()
            .id_salt("sender_choices")
            .max_height(175.)
            .show(ui, |ui| {
                for node in nodes {
                    let mut enabled = draft.senders.contains(&node.id);
                    if ui
                        .checkbox(&mut enabled, node_name(node))
                        .setup_help("Send the same message series from this radio using the configured start timing.")
                        .changed()
                    {
                        if enabled {
                            draft.senders.insert(node.id);
                        } else {
                            draft.senders.remove(&node.id);
                        }
                    }
                }
            });
    })
    .header_response
    .setup_help("Schedule the same traffic from more than one network radio.");
}

fn workload(ui: &mut egui::Ui, draft: &mut SimulationDraft, nodes: &[&NodeProfile]) {
    ui.heading("Traffic");
    ui.horizontal_wrapped(|ui| {
        ui.radio_value(&mut draft.direct, false, "Group flood")
            .setup_help("Send a group message and measure delivery at the selected recipient.");
        ui.radio_value(&mut draft.direct, true, "Direct message (DM)")
            .setup_help("Send to the selected recipient and track its reply. MeshCore can use an ordered relay path.");
    });
    ui.horizontal_wrapped(|ui| {
        for (label, count, spacing, help) in [
            (
                "One message",
                1,
                100,
                "Schedule one message from each sender.",
            ),
            (
                "Burst of 3",
                3,
                100,
                "Schedule three messages per sender, 100 ms apart.",
            ),
            (
                "Check-ins",
                3,
                1000,
                "Schedule three messages per sender, one second apart.",
            ),
        ] {
            let selected = draft.count == count && (count == 1 || draft.interval_ms == spacing);
            if ui
                .add(crate::app::ui::selection_button(selected, label))
                .setup_help(help)
                .clicked()
            {
                draft.count = count;
                draft.interval_ms = spacing;
                draft.end_ms =
                    (u64::from(count - 1) * spacing + draft.deadline_ms + 1000).min(600_000);
            }
        }
    });
    ui.weak(format!(
        "{} bytes each · {}{} ms deadline",
        draft.payload,
        if draft.count > 1 {
            format!("{} ms apart · ", draft.interval_ms)
        } else {
            String::new()
        },
        draft.deadline_ms,
    ));
    let meshcore_sender = draft
        .senders
        .iter()
        .any(|&id| draft.firmware_for(id) == Some(Firmware::MeshCore118));
    if draft.direct && (meshcore_sender || draft.direct_path.is_some()) {
        direct_path(ui, draft, nodes);
    }
    ui.weak(if draft.jitter_ms == 0 {
        "Fixed sender start times".into()
    } else {
        format!("Sender start jitter 0–{} ms", draft.jitter_ms)
    });
    let mut group_enabled = draft.group_stream.is_some();
    if ui.checkbox(&mut group_enabled, "Add a group flood stream")
        .setup_help("Send group packets alongside the primary traffic using the same payload, count and spacing.").changed() {
        draft.group_stream = group_enabled.then(Default::default);
    }
    if let Some(group) = &mut draft.group_stream {
        for (label, value) in [
            ("Group sender", &mut group.sender),
            ("Group recipient", &mut group.recipient),
        ] {
            let text = nodes
                .iter()
                .find(|node| Some(node.id) == *value)
                .map_or_else(
                    || label.to_owned(),
                    |node| format!("{label} · {}", node_name(node)),
                );
            egui::ComboBox::from_id_salt(label)
                .selected_text(text)
                .show_ui(ui, |ui| {
                    for node in nodes {
                        ui.selectable_value(value, Some(node.id), node_name(node))
                            .setup_help("Use this enabled project radio for the group stream.");
                    }
                })
                .response
                .setup_help("Choose the group stream's source and intended recipient.");
        }
        field(
            ui,
            "Group start (ms)",
            &mut group.offset_ms,
            0..=599_999,
            "Start the group stream this long after the primary stream.",
        );
    }
    ui.collapsing("Message and timing settings", |ui| {
        field(
            ui,
            "Messages per sender",
            &mut draft.count,
            1..=4096,
            "At most 4,096 total messages.",
        );
        field(
            ui,
            "Spacing (ms)",
            &mut draft.interval_ms,
            0..=600_000,
            "Spacing between messages from the same sender. Zero sends a burst.",
        );
        field(
            ui,
            "Payload (bytes)",
            &mut draft.payload,
            1..=160,
            "Encoded payload length, without message text.",
        );
        field(
            ui,
            "Deadline (ms)",
            &mut draft.deadline_ms,
            1..=600_000,
            "Time since a message was scheduled until it counts as late.",
        );
        if draft.direct && meshcore_sender {
            ui.horizontal_wrapped(|ui| {
                ui.label("MeshCore retry");
                for (label, policy, help) in [
                    (
                        "None",
                        CompanionRetry::None,
                        "Send once. Do not retry after a reply timeout.",
                    ),
                    (
                        "Repeat",
                        CompanionRetry::Repeat,
                        "Retry with the same route after a reply timeout.",
                    ),
                    (
                        "Rediscover",
                        CompanionRetry::Rediscover,
                        "Retry using a flood to rediscover the route after a reply timeout.",
                    ),
                ] {
                    ui.radio_value(&mut draft.retry, policy, label)
                        .setup_help(help);
                }
            });
        }
        ui.collapsing("Advanced timing and limits", |ui| {
            field(ui, "Sender start jitter (ms)", &mut draft.jitter_ms, 0..=599_999,
                "Each seed draws an independent start delay per sender and stream up to this value. Paired alternatives use the same delays.");
            field(
                ui,
                "Observation (ms)",
                &mut draft.end_ms,
                1..=600_000,
                "All scheduled messages must start before observation ends.",
            );
            field(
                ui,
                "Drain (ms)",
                &mut draft.drain_ms,
                0..=600_000,
                "Optional listening time after the observation window.",
            );
            field(
                ui,
                "Seed",
                &mut draft.seed,
                0..=u64::from(u32::MAX),
                "Reproduce random choices. A paired run shares the current seed.",
            );
            let cap = Limits::default();
            field(
                ui,
                "Events",
                &mut draft.limits.events,
                1..=cap.events,
                "Stop the study as incomplete at the processing limit.",
            );
            field(
                ui,
                "Pending events",
                &mut draft.limits.pending_events,
                1..=cap.pending_events,
                "Limit scheduled events in the queue.",
            );
            field(
                ui,
                "Work units",
                &mut draft.limits.work_units,
                1..=cap.work_units,
                "Limit the computation charged to each run.",
            );
            field(
                ui,
                "Memory (bytes)",
                &mut draft.limits.memory_bytes,
                1..=cap.memory_bytes,
                "Limit the model's accounted memory.",
            );
            field(
                ui,
                "Retained events",
                &mut draft.limits.trace_rows,
                0..=8192,
                "Limit retained replay detail. Outcome counts are independent.",
            );
        })
        .header_response
        .setup_help("Configure the observation, seed and worker resource limits.");
    })
    .header_response
    .setup_help("Edit traffic size, spacing, deadline, reply handling and run limits.");
}

fn field<N: egui::emath::Numeric>(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut N,
    range: std::ops::RangeInclusive<N>,
    help: &str,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(label);
        ui.add(drag_value(value).range(range)).setup_help(help);
    });
}

fn direct_path(ui: &mut egui::Ui, draft: &mut SimulationDraft, nodes: &[&NodeProfile]) {
    let mut explicit = draft.direct_path.is_some();
    if ui
        .checkbox(&mut explicit, "Set a MeshCore relay path")
        .setup_help(
            "Supply a known relay sequence for the DM. Clear this to let MeshCore discover a path.",
        )
        .changed()
    {
        draft.direct_path = explicit.then(Vec::new);
    }
    let Some(path) = &mut draft.direct_path else {
        ui.weak("MeshCore discovers the path during the run.");
        return;
    };
    ui.horizontal_wrapped(|ui| {
        let hops = path.iter().map(|&id| {
            nodes
                .iter()
                .find(|node| node.id == id)
                .map_or_else(|| format!("Radio #{id}"), |node| node_name(node))
        });
        let path_label = std::iter::once("From".to_owned())
            .chain(hops)
            .chain(std::iter::once("To".to_owned()))
            .collect::<Vec<_>>()
            .join(" → ");
        ui.label(path_label)
            .on_hover_text("The ordered route from the selected sender to the recipient.");
        if !path.is_empty()
            && ui
                .small_button("Undo last hop")
                .setup_help("Remove the last radio from the relay sequence.")
                .clicked()
        {
            path.pop();
        }
    });
    if path.len() < 63 {
        egui::ComboBox::from_id_salt("direct_path_hop")
            .selected_text("Add relay hop")
            .show_ui(ui, |ui| {
                for node in nodes.iter().filter(|node| {
                    !draft.senders.contains(&node.id) && draft.target != Some(node.id)
                }) {
                    if ui
                        .button(node_name(node))
                        .setup_help("Append this radio to the relay sequence.")
                        .clicked()
                    {
                        path.push(node.id);
                        ui.close();
                    }
                }
            })
            .response
            .setup_help("Choose the ordered relay hops for the primary MeshCore stream.");
    }
}

fn firmware_picker(ui: &mut egui::Ui, draft: &mut SimulationDraft) {
    ui.horizontal_wrapped(|ui| {
        ui.label("Default firmware");
        for (firmware, label, help) in [
            (Firmware::MeshCore118, "MeshCore", "Use MeshCore 1.18 for radios that inherit the study firmware."),
            (Firmware::Meshtastic2716, "Meshtastic", "Use Meshtastic 2.7.16 with Rebroadcast All for radios that inherit the study firmware."),
        ] {
            if ui.radio(draft.firmware == Some(firmware), label).setup_help(help).clicked() {
                draft.set_firmware(firmware);
            }
        }
    });
    if let Some(firmware) = draft.firmware {
        let (endpoint, relay) = match firmware {
            Firmware::MeshCore118 => ("Companion", "Simple repeater"),
            Firmware::Meshtastic2716 => ("Client", "Router"),
        };
        ui.weak(format!(
            "Project users → {endpoint} · Project repeaters → {relay}"
        ));
    }
}

fn model(
    ui: &mut egui::Ui,
    draft: &mut SimulationDraft,
    mesh: &MeshNetwork,
    nodes: &[&NodeProfile],
) {
    ui.heading("Network model");
    let hidden = nodes.iter().filter(|node| node.hidden).count();
    let paths = nodes.len() * nodes.len().saturating_sub(1);
    ui.weak(if hidden > 0 {
        format!("{paths} terrain paths · {hidden} hidden radios included")
    } else {
        format!("{paths} terrain paths")
    });
    let mut differences = modem_differences(mesh, nodes);
    if let Some(alternative) = draft.alternative.and_then(|id| {
        mesh.config
            .alternatives
            .iter()
            .find(|option| option.id == id)
    }) {
        use crate::analysis::alternative::SiteEdit;
        for edit in &alternative.edits {
            let system = match edit {
                SiteEdit::Change { proposed, .. } => proposed.system.as_deref(),
                SiteEdit::Add { node } => node.system_id.as_deref(),
            };
            if let Some(system) = system.and_then(|id| mesh.get_system(id))
                && let Some(phy) = super::simulation::modem_difference(system)
                && !differences.iter().any(|(name, _)| name == &system.name)
            {
                differences.push((system.name.clone(), phy));
            }
        }
    }
    ui.collapsing("Radio assumptions", |ui| {
        ui.label("Effective modem · SF7, 125 kHz, 4/5 coding rate, 8-symbol preamble");
        ui.weak("Power, carrier and antennas come from the project. Receiver and noise behavior follow the simulator’s modem.");
        ui.weak("Application channels define who accepts a message. Radios on different application channels can still interfere.");
        if !differences.is_empty() {
            for (name, requested) in &differences {
                ui.label(format!("{name} · Requested modem: {requested}"));
            }
            ui.checkbox(&mut draft.accept_modem, "Use the available modem for this study")
                .setup_help("Acknowledge the difference from the project’s requested modem. Project settings stay intact.");
        }
        station_overrides(ui, draft, mesh, nodes);
    }).header_response.setup_help("Review the effective modem, application channels and study-only roles.");
}

fn station_overrides(
    ui: &mut egui::Ui,
    draft: &mut SimulationDraft,
    mesh: &MeshNetwork,
    nodes: &[&NodeProfile],
) {
    let roles = draft.firmware.map(roles_for_firmware);
    ui.collapsing("Set a group override", |ui| {
        ui.label("Choose a group and apply a study-only role or application channel.");
        let binding = ui.id().with("traffic_group");
        let mut group = ui
            .data(|data| data.get_temp::<Option<String>>(binding))
            .unwrap_or_default();
        egui::ComboBox::from_id_salt("traffic_groups")
            .selected_text(
                group
                    .as_deref()
                    .and_then(|id| mesh.get_group(id))
                    .map_or("All radios", |group| &group.name),
            )
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut group, None, "All radios")
                    .setup_help("Apply to all enabled radios.");
                for item in mesh
                    .groups
                    .values()
                    .filter(|group| nodes.iter().any(|node| node.in_group(&group.id)))
                {
                    ui.selectable_value(&mut group, Some(item.id.clone()), &item.name)
                        .setup_help("Apply to enabled radios in this group.");
                }
            })
            .response
            .setup_help("Select the radios affected by the group override.");
        ui.data_mut(|data| data.insert_temp(binding, group.clone()));
        let ids = || {
            nodes
                .iter()
                .filter(|node| group.as_ref().is_none_or(|group| node.in_group(group)))
                .map(|node| node.id)
        };
        ui.horizontal_wrapped(|ui| {
            for role in roles.into_iter().flatten() {
                if ui
                    .button(role_name(role))
                    .setup_help("Set this role on group radios whose firmware supports it.")
                    .clicked()
                {
                    for id in ids() {
                        if draft
                            .firmware_for(id)
                            .is_some_and(|firmware| roles_for_firmware(firmware).contains(&role))
                        {
                            draft.overrides.entry(id).or_default().role = Some(role);
                        }
                    }
                }
            }
        });
        let channel_key = ui.id().with("traffic_group_channel");
        let mut channel = ui
            .data(|data| data.get_temp::<u64>(channel_key))
            .unwrap_or(1);
        field(
            ui,
            "Application channel",
            &mut channel,
            1..=65535,
            "Radios with matching application channels can exchange supported messages.",
        );
        ui.data_mut(|data| data.insert_temp(channel_key, channel));
        ui.horizontal_wrapped(|ui| {
            if ui
                .button("Apply channel")
                .setup_help("Set this application channel on every radio in the selected group.")
                .clicked()
            {
                for id in ids() {
                    draft.overrides.entry(id).or_default().channel = channel;
                }
            }
            if ui
                .button("Clear role and channel")
                .setup_help(
                    "Return the role and application channel of each group radio to its default.",
                )
                .clicked()
            {
                for id in ids() {
                    draft.overrides.remove(&id);
                }
            }
        });
    })
    .header_response
    .setup_help("Apply role and application channel assumptions to network groups.");

    egui::ScrollArea::vertical().id_salt("radio_assumptions").max_height(230.).show(ui, |ui| {
        for node in nodes {
            let old = draft.overrides.get(&node.id).copied().unwrap_or_default();
            let mut role = old.role;
            let mut channel = old.channel.max(1);
            ui.push_id(node.id, |ui| {
                ui.strong(node_name(node));
                if let Some(radio) = mesh.resolve_node(node.id) {
                    ui.weak(format!("{:.2} dBm · {:.3} MHz · {}",
                        radio.tx_power_dbm, radio.radio.mhz(mesh.frequency_mhz),
                        if node.hidden { "Hidden project radio" } else { node.node_type.label() }
                    ));
                }
                ui.horizontal_wrapped(|ui| {
                    let old_firmware = draft.firmware_overrides.get(&node.id).copied();
                    let mut firmware = old_firmware;
                    egui::ComboBox::from_id_salt("firmware")
                        .selected_text(match firmware {
                            None => "Study firmware",
                            Some(Firmware::MeshCore118) => "MeshCore 1.18",
                            Some(Firmware::Meshtastic2716) => "Meshtastic 2.7.16",
                        })
                        .show_ui(ui, |ui| {
                            for (value, label) in [(None, "Study firmware"), (Some(Firmware::MeshCore118), "MeshCore 1.18"),
                                (Some(Firmware::Meshtastic2716), "Meshtastic 2.7.16")] {
                                ui.selectable_value(&mut firmware, value, label)
                                    .setup_help("Choose a firmware model for this radio.");
                            }
                        }).response.setup_help("Choose firmware independently of this radio’s role.");
                    if firmware != old_firmware {
                        if let Some(firmware) = firmware {
                            draft.firmware_overrides.insert(node.id, firmware);
                        } else {
                            draft.firmware_overrides.remove(&node.id);
                        }
                    }
                    if let Some(roles) = draft.firmware_for(node.id).map(roles_for_firmware) {
                        egui::ComboBox::from_id_salt("role")
                            .selected_text(draft.role(node).map_or_else(
                                || "Use study mapping".to_owned(),
                                |value| format!("{} · {}", role_name(value),
                                    if role == Some(value) { "override" } else { "automatic" }),
                            ))
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut role, None, "Use study mapping")
                                    .setup_help("Use the role assigned to this project node type by the study.");
                                for value in roles {
                                    ui.selectable_value(&mut role, Some(value), role_name(value))
                                        .setup_help("Use this explicit role for the study.");
                                }
                            })
                            .response
                            .setup_help("Review or override this radio’s role for the selected firmware model.");
                    }
                    ui.label("App channel");
                    ui.add(drag_value(&mut channel).range(1..=65535)).setup_help("Use the same application channel for radios expected to exchange messages.");
                });
            });
            if role != old.role || channel != old.channel.max(1) {
                if role.is_none() && channel == 1 { draft.overrides.remove(&node.id); }
                else { draft.overrides.insert(node.id, Override { role, channel }); }
            }
            ui.separator();
        }
    });
}

fn comparison(
    ui: &mut egui::Ui,
    sim: &mut SimulationState,
    mesh: &MeshNetwork,
    nodes: &[&NodeProfile],
    differences: &[&str],
) {
    ui.heading("Network version");
    let name = sim
        .draft
        .alternative
        .and_then(|id| {
            mesh.config
                .alternatives
                .iter()
                .find(|option| option.id == id)
        })
        .map_or("Open network", |option| &option.name);
    egui::ComboBox::from_id_salt("traffic_network_version")
        .selected_text(name)
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut sim.draft.alternative, None, "Open network")
                .setup_help("Run the current project radio layout.");
            for option in mesh.config.alternatives.iter() {
                ui.selectable_value(&mut sim.draft.alternative, Some(option.id), &option.name)
                    .setup_help(
                        "Run this saved network alternative without applying it to the project.",
                    );
            }
        })
        .response
        .setup_help("Choose the authored network version for this run.");
    if let Some(option) = sim.draft.alternative.and_then(|id| {
        mesh.config
            .alternatives
            .iter()
            .find(|option| option.id == id)
    }) {
        for edit in &option.edits {
            ui.weak(edit.summary());
        }
    }
    let Some(baseline) = &sim.baseline else {
        return;
    };
    let baseline = Arc::clone(baseline);
    ui.horizontal_wrapped(|ui| {
        ui.strong(format!("Baseline · {}", baseline.project.name));
        if ui
            .small_button("Unpin baseline")
            .setup_help("Run the current setup independently.")
            .clicked()
        {
            sim.baseline = None;
        }
    });
    let mut changes = 0;
    let current = sim.draft.radios(mesh, nodes);
    for node in nodes {
        let old = baseline.project.nodes.iter().find(|old| old.id == node.id);
        let role_changed = current.iter().find(|r| r.id == node.id)
            != baseline.project.radios.iter().find(|r| r.id == node.id);
        if old != mesh.resolve_node(node.id).as_ref() || role_changed {
            changes += 1;
            if changes <= 8 {
                ui.weak(format!("Changed radio · {}", node_name(node)));
            }
        }
    }
    for missing in baseline
        .project
        .nodes
        .iter()
        .filter(|node| !nodes.iter().any(|n| n.id == node.id))
    {
        changes += 1;
        if changes <= 8 {
            ui.weak(format!("Removed radio · {}", missing.name));
        }
    }
    if changes > 8 {
        ui.weak(format!("{} more radio changes", changes - 8));
    }
    if baseline.project.frequency_mhz != mesh.frequency_mhz {
        ui.weak(format!(
            "Project carrier · {:.3} → {:.3} MHz",
            baseline.project.frequency_mhz, mesh.frequency_mhz
        ));
    }
    if differences.is_empty() {
        ui.weak("Both cases use the same traffic, observation window and current seed.");
        return;
    }
    ui.colored_label(
        ui.visuals().warn_fg_color,
        format!("Match the baseline traffic: {}.", differences.join(", ")),
    );
    ui.collapsing("Restore individual traffic settings", |ui| {
        let base = &baseline.project.draft;
        for &difference in differences {
            let (label, restore): (String, fn(&mut SimulationDraft, &SimulationDraft)) =
                match difference {
                    "senders" => (
                        format!("Restore {} saved sender(s)", base.senders.len()),
                        |now, old| now.senders.clone_from(&old.senders),
                    ),
                    "firmware model" => (
                        "Restore firmware for message endpoints".into(),
                        |now, old| {
                            for id in old.traffic_endpoints() {
                                if let Some(firmware) = old.firmware_for(id) {
                                    now.firmware_overrides.insert(id, firmware);
                                }
                            }
                        },
                    ),
                    "recipient" => (
                        format!(
                            "Restore recipient {}",
                            base.target
                                .and_then(|id| mesh.get_node(id))
                                .map_or_else(|| "from baseline".into(), node_name)
                        ),
                        |now, old| now.target = old.target,
                    ),
                    "message count" => (
                        format!("Set messages per sender to {}", base.count),
                        |now, old| now.count = old.count,
                    ),
                    "payload size" => (
                        format!("Set payload to {} bytes", base.payload),
                        |now, old| now.payload = old.payload,
                    ),
                    "spacing" => (
                        format!("Set spacing to {} ms", base.interval_ms),
                        |now, old| now.interval_ms = old.interval_ms,
                    ),
                    "deadline" => (
                        format!("Set deadline to {} ms", base.deadline_ms),
                        |now, old| now.deadline_ms = old.deadline_ms,
                    ),
                    "reply mode" => (
                        if base.direct {
                            "Request direct reply".into()
                        } else {
                            "Use group messages".into()
                        },
                        |now, old| now.direct = old.direct,
                    ),
                    "direct path" => ("Restore direct path".into(), |now, old| {
                        now.direct_path.clone_from(&old.direct_path)
                    }),
                    "group stream" => ("Restore group stream".into(), |now, old| {
                        now.group_stream = old.group_stream
                    }),
                    "sender start jitter" => (
                        format!("Set sender start jitter to {} ms", base.jitter_ms),
                        |now, old| now.jitter_ms = old.jitter_ms,
                    ),
                    "retry policy" => (format!("Use {:?} retry policy", base.retry), |now, old| {
                        now.retry = old.retry
                    }),
                    "observation and drain" => (
                        format!("Observe {} ms and drain {} ms", base.end_ms, base.drain_ms),
                        |now, old| {
                            now.end_ms = old.end_ms;
                            now.drain_ms = old.drain_ms;
                        },
                    ),
                    _ => continue,
                };
            let help = if difference == "firmware model" {
                "Use the baseline firmware for senders and recipients so the packet formats match."
            } else {
                "Restore only this traffic setting from the completed baseline."
            };
            if ui.button(label).setup_help(help).clicked() {
                restore(&mut sim.draft, base);
            }
        }
    })
    .header_response
    .setup_help("Review each mismatch and restore only the settings you choose.");
}
