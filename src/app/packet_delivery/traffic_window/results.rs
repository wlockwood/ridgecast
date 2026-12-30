use super::{SimulationState, Study};
use crate::graph::routing::MeshNetwork;
use ridgecast_engine::simulation::report::{Outcome, ReceptionStats, Recipient, Summary};

const ARRIVED: egui::Color32 = egui::Color32::from_rgb(111, 217, 181);
const WARNING: egui::Color32 = egui::Color32::from_rgb(250, 191, 115);

pub(super) fn show(
    ui: &mut egui::Ui,
    sim: &mut SimulationState,
    study: &Study,
    mesh: &MeshNetwork,
    history: bool,
) {
    if !history
        && sim.trial_study.is_some()
        && ui
            .add_enabled(
                sim.cancel.is_none() && sim.file.is_none(),
                egui::Button::new("Back to trials"),
            )
            .on_hover_text("Return to the batch that supplied this run.")
            .on_disabled_hover_text("Wait for the current job to finish or choose Stop.")
            .clicked()
    {
        sim.back_to_trials();
        return;
    }
    let case_name = |variant: usize| {
        study
            .local
            .as_ref()
            .and_then(|local| local.cases.get(variant))
            .map_or_else(
                || {
                    if variant == 0 {
                        "Baseline".into()
                    } else {
                        "Variant".into()
                    }
                },
                |case| case.project.name.clone(),
            )
    };
    if study.runs.len() == 2 {
        ui.horizontal_wrapped(|ui| {
            for (i, run) in study.runs.iter().enumerate() {
                let outcomes = run.result.as_ref().map_or_else(String::new, |result| {
                    if study.trials.is_empty() {
                        format!(" · {} / {}", result.summary.timely, result.summary.eligible)
                    } else {
                        String::new()
                    }
                });
                let title = if i == 0 { "Baseline" } else { "Variant" };
                if ui
                    .selectable_label(sim.cursor.variant == i, format!("{title}{}", outcomes))
                    .on_hover_text(format!("View results and replay for {}.", case_name(i)))
                    .clicked()
                    && sim.cursor.variant != i
                {
                    sim.reset_replay();
                    sim.cursor.variant = i;
                    sim.trial_receiver = None;
                    sim.cursor.row = sim.cursor.preferred_event(run, None);
                }
            }
        });
        let (baseline, variant) = (case_name(0), case_name(1));
        if baseline != variant {
            ui.weak(format!("{baseline} → {variant} · matched traffic"));
        }
        comparison_changes(ui, study);
    }
    let Some(run) = study.runs.get(sim.cursor.variant) else {
        return;
    };
    let case = study
        .local
        .as_ref()
        .and_then(|local| local.cases.get(sim.cursor.variant));
    let name = |alias: u64| {
        case.and_then(|case| {
            alias
                .checked_sub(1)
                .and_then(|index| case.project.nodes.get(index as usize))
        })
        .map_or_else(
            || format!("R{alias}"),
            |node| {
                if node.name.is_empty() {
                    format!("Radio #{}", node.id)
                } else {
                    node.name.clone()
                }
            },
        )
    };
    if let Some(case) = case.filter(|_| !history) {
        if !case.project.matches_project(mesh) || sim.rf_changed {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                if case.project.draft.alternative.is_some() {
                    "Saved alternative snapshot · map highlights require the matching network."
                } else {
                    "Network or RF settings changed since this run. Map highlights are paused."
                },
            );
        } else if case.project.draft != sim.draft {
            ui.weak("Completed study · Setup has changes");
        }
    }
    if run.unknown {
        ui.colored_label(
            ui.visuals().warn_fg_color,
            "Missing radio evidence · Later events may be provisional.",
        );
    }
    if !study.trials.is_empty() {
        if let Some(result) = &run.result {
            let pairs = result
                .messages
                .iter()
                .map(|message| (message.source, message.recipient))
                .collect::<std::collections::BTreeSet<_>>();
            for &(source, target) in pairs.iter().take(3) {
                ui.strong(format!("{} → {}", name(source), name(target)));
            }
            if pairs.len() > 3 {
                ui.weak(format!("{} more endpoint pairs", pairs.len() - 3));
            }
        }
        if let Some(case) = case {
            let draft = &case.project.draft;
            let firmware = super::super::simulation::firmware_name;
            ui.weak(format!(
                "{} · {} · {}",
                case.project.name,
                draft.firmware.map_or("Per-radio firmware", firmware),
                if draft.jitter_ms == 0 {
                    "Fixed sender start times".into()
                } else {
                    format!("Sender start jitter 0–{} ms", draft.jitter_ms)
                }
            ));
            if !draft.firmware_overrides.is_empty() {
                ui.collapsing("Firmware overrides", |ui| {
                    for (index, radio) in case.project.radios.iter().enumerate() {
                        if draft.firmware_overrides.contains_key(&radio.id) {
                            ui.label(format!(
                                "{} · {}",
                                name(index as u64 + 1),
                                firmware(radio.firmware)
                            ));
                        }
                    }
                })
                .header_response
                .on_hover_text("Show the modeled firmware of radios with explicit overrides.");
            }
        }
        trials(ui, sim, study, &name, history);
        return;
    }
    if let Some(result) = &run.result {
        if let Some(receiver) = run.collision_receiver {
            ui.heading(format!("Collisions at {}", name(receiver)));
            collisions(ui, sim, study, run, result, &name, history);
            return;
        }
        if ui.available_width() >= 570. {
            ui.columns(2, |columns| {
                ledger(&mut columns[0], sim, run, result, &name);
                detail(&mut columns[1], sim, study, run, result, &name, history);
            });
        } else {
            ledger(ui, sim, run, result, &name);
            ui.separator();
            detail(ui, sim, study, run, result, &name, history);
        }
    } else {
        legacy(ui, sim, run, &name);
    }
}

fn comparison_changes(ui: &mut egui::Ui, study: &Study) {
    use super::super::simulation::{firmware_name, role_name};

    let Some(local) = &study.local else { return };
    let [baseline, variant] = local.cases.as_slice() else {
        return;
    };
    let mut changes = Vec::new();
    for (i, radio) in variant.project.radios.iter().enumerate() {
        let node = &variant.project.nodes[i];
        let Ok(j) = baseline
            .project
            .radios
            .binary_search_by_key(&radio.id, |r| r.id)
        else {
            changes.push(format!("{} added", node.name));
            continue;
        };
        let before = &baseline.project.radios[j];
        let prior_node = &baseline.project.nodes[j];
        let mut values = Vec::new();
        if before.firmware != radio.firmware {
            values.push(format!(
                "firmware {} → {}",
                firmware_name(before.firmware),
                firmware_name(radio.firmware)
            ));
        }
        if before.role != radio.role {
            values.push(format!(
                "role {} → {}",
                role_name(before.role),
                role_name(radio.role)
            ));
        }
        if before.channel != radio.channel {
            values.push(format!("channel {} → {}", before.channel, radio.channel));
        }
        if before.power != radio.power {
            values.push(format!(
                "power {:.1} → {:.1} dBm",
                before.power, radio.power
            ));
        }
        if (prior_node.lat, prior_node.lon) != (node.lat, node.lon) {
            values.push("moved".to_owned());
        }
        if (
            prior_node.antenna_height_agl,
            prior_node.antenna_height_reference,
        ) != (node.antenna_height_agl, node.antenna_height_reference)
        {
            values.push("antenna height changed".to_owned());
        }
        if !values.is_empty() {
            changes.push(format!("{} · {}", node.name, values.join(" · ")));
        }
    }
    for (i, radio) in baseline.project.radios.iter().enumerate() {
        if variant
            .project
            .radios
            .binary_search_by_key(&radio.id, |r| r.id)
            .is_err()
        {
            changes.push(format!("{} removed", baseline.project.nodes[i].name));
        }
    }
    if let (Some(before), Some(after)) = (baseline.medium.settings(), variant.medium.settings())
        && (before.propagation != after.propagation
            || before.land_cover != after.land_cover
            || before.terrain_configuration != after.terrain_configuration
            || before.worldcover_configuration != after.worldcover_configuration
            || before.scene_deletion_revision != after.scene_deletion_revision)
    {
        changes.push("Propagation or terrain settings changed".to_owned());
    }
    if let [first, more @ ..] = changes.as_slice() {
        ui.label(format!("Variant change · {first}"));
        if !more.is_empty() {
            ui.collapsing(format!("{} more changes", more.len()), |ui| {
                for change in more {
                    ui.label(change);
                }
            })
            .header_response
            .on_hover_text("Show more differences from the baseline.");
        }
    }
}

fn collisions(
    ui: &mut egui::Ui,
    sim: &mut SimulationState,
    study: &Study,
    run: &super::super::reports::StudyRun,
    result: &super::super::reports::RecordedResult,
    name: &impl Fn(u64) -> String,
    history: bool,
) {
    ui.weak(format!(
        "Seed {} · {} recorded events",
        study.seed,
        run.events.len()
    ));
    if run.events.is_empty() {
        ui.label("No collision events were retained for this receiver.");
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt("receiver_collisions")
        .max_height(170.)
        .show_rows(
            ui,
            ui.spacing().interact_size.y,
            run.events.len(),
            |ui, rows| {
                for index in rows {
                    let event = &run.events[index];
                    let selected = sim
                        .cursor
                        .event(run, sim.replay.as_ref())
                        .is_some_and(|row| std::ptr::eq(row, event));
                    let tx = event.tx.map_or_else(|| "Unknown sender".into(), name);
                    let label = format!(
                        "{:.2} ms · Message {} · {}",
                        event.at as f64 / 1000.,
                        event.message,
                        tx
                    );
                    if ui
                        .add(egui::Button::selectable(selected, &label).truncate())
                        .on_hover_text(format!(
                            "{label}\nShow this collision on the map and read the message outcome."
                        ))
                        .clicked()
                    {
                        sim.stop_replay();
                        sim.cursor.select_index(run, index);
                    }
                }
            },
        );
    ui.separator();
    detail(ui, sim, study, run, result, name, history);
}

fn reception_summary(ui: &mut egui::Ui, stats: ReceptionStats) {
    if let Some(rate) = stats.collision_rate() {
        ui.strong(format!(
            "Modeled collision loss · {:.1}% · {} / {} receptions",
            rate * 100.,
            stats.collisions,
            stats.eligible()
        )).on_hover_text("The denominator counts decoded frames, collisions and other known losses. A message can contribute multiple receptions as it is relayed or retried.");
    } else {
        ui.weak("Modeled collision loss unavailable · No eligible receptions");
    }
    ui.weak(format!("{} receiver busy · {} interrupted · {} weak · {} deaf · {} incompatible · {} still on air at cutoff",
        stats.receiver_busy, stats.interrupted, stats.weak, stats.deaf, stats.incompatible, stats.censored));
}

fn trials(
    ui: &mut egui::Ui,
    sim: &mut SimulationState,
    study: &Study,
    name: &impl Fn(u64) -> String,
    history: bool,
) {
    ui.heading(format!(
        "{} trials · Seeds {}–{}",
        study.trials.len(),
        study.trials[0].seed,
        study.trials.last().unwrap().seed
    ));
    paired_collisions(ui, study);
    let mut pooled = ReceptionStats::default();
    let mut assessed = 0;
    let mut rates = Vec::new();
    let mut timely = 0;
    let mut eligible = 0;
    let mut confirmations = 0;
    let mut confirmation_eligible = 0;
    let mut unknown = 0;
    let mut censored = 0;
    let mut retries = 0;
    let mut busiest = 0.0_f64;
    let mut worst_p95 = None;
    let run = &study.runs[sim.cursor.variant];
    let previous_receiver = sim.trial_receiver;
    let alternative = study
        .local
        .as_ref()
        .and_then(|local| local.cases.get(sim.cursor.variant))
        .is_some_and(|case| case.project.draft.alternative.is_some());
    let mut receivers = vec![ReceptionStats::default(); run.profiles.len()];
    let idle = sim.cancel.is_none() && sim.file.is_none();
    for trial in &study.trials {
        let result = &trial.variants[sim.cursor.variant];
        timely += u64::from(result.summary.timely);
        eligible += u64::from(result.summary.eligible);
        confirmations += u64::from(result.summary.confirmed);
        confirmation_eligible += u64::from(result.summary.confirmation_eligible);
        unknown += u64::from(result.summary.unknown);
        censored += u64::from(result.summary.censored);
        retries += u64::from(result.summary.retries.unwrap_or_default());
        busiest = busiest.max(result.busiest_fraction.unwrap_or_default());
        worst_p95 = worst_p95.max(result.summary.latency.p95_us);
        if let Some(stats) = result.summary.reception {
            assessed += 1;
            pooled.merge(stats);
            rates.extend(stats.collision_rate());
            for (all, stats) in receivers.iter_mut().zip(&result.receivers) {
                if let Some(stats) = stats {
                    all.merge(*stats);
                }
            }
        }
    }
    ui.label(format!(
        "{timely} / {eligible} eligible messages arrived on time"
    ))
    .on_hover_text("Counts messages whose delivery outcome was known by the end of the study.");
    if unknown != 0 || censored != 0 {
        ui.colored_label(
            WARNING,
            format!("{unknown} unknown deliveries · {censored} deadlines still open"),
        );
    }
    if let Some(result) = &run.result
        && result.missing_paths > 0
    {
        ui.weak(format!(
            "{} directions lack a received-power estimate.",
            result.missing_paths
        ));
    }
    if confirmation_eligible > 0 {
        ui.label(format!(
            "{confirmations} / {confirmation_eligible} confirmations arrived on time"
        ));
    }
    if assessed > 0 {
        reception_summary(ui, pooled);
        if rates.len() > 1 {
            rates.sort_unstable_by(f64::total_cmp);
            ui.weak(format!(
                "Trial rates ranged from {:.1}% to {:.1}%",
                rates[0] * 100.,
                rates[rates.len() - 1] * 100.
            ));
        }
        let mut ranked = receivers
            .iter()
            .enumerate()
            .filter(|(_, stats)| stats.eligible() > 0)
            .collect::<Vec<_>>();
        ranked.sort_by_key(|&(index, stats)| (std::cmp::Reverse(stats.collisions), index));
        if let Some(&(index, stats)) = ranked.first().filter(|(_, stats)| stats.collisions > 0)
            && !history
            && sim.trial_receiver.is_none()
            && ui
                .button(format!(
                    "Inspect collisions at {} · {} collisions",
                    name(index as u64 + 1),
                    stats.collisions
                ))
                .on_hover_text("Find the trials with collisions at this receiver.")
                .clicked()
        {
            sim.trial_receiver = Some(index as u64 + 1);
        }
        ui.collapsing("Collisions by receiver", |ui| {
            for (i, stats) in ranked {
                let alias = i as u64 + 1;
                let text = format!(
                    "{} · {} / {}",
                    name(alias),
                    stats.collisions,
                    stats.eligible()
                );
                if !history && stats.collisions > 0 {
                    if ui
                        .selectable_label(sim.trial_receiver == Some(alias), text)
                        .on_hover_text(
                            "Show the seeds with recorded collision losses at this receiver.",
                        )
                        .clicked()
                    {
                        sim.trial_receiver = Some(alias);
                    }
                } else {
                    ui.label(text);
                }
            }
        })
        .header_response
        .on_hover_text("Inspect collision losses and eligible receptions at each radio.");
    }
    if assessed == study.trials.len() {
        ui.label(format!(
            "{retries} sender retries · Busiest radio across trials {:.1}%",
            busiest * 100.
        ));
    }
    if let Some(p95) = worst_p95 {
        ui.weak(format!(
            "Highest trial p95 delivery latency · {:.2} ms",
            p95 as f64 / 1000.
        ));
    }
    if assessed < study.trials.len() {
        ui.weak(format!(
            "Collision evidence available for {assessed} / {} trials",
            study.trials.len()
        ));
    }
    ui.collapsing("Trial settings", |ui| {
        ui.label(&run.settings);
    })
    .header_response
    .on_hover_text(
        "Inspect the traffic timing, radio model and observation window used across seeds.",
    );
    ui.separator();
    if let Some(receiver) = sim.trial_receiver {
        let filter = ui.horizontal_wrapped(|ui| {
            ui.strong(format!("Trials with collisions at {}", name(receiver)));
            if ui
                .small_button("Show all trials")
                .on_hover_text("Clear the receiver filter.")
                .clicked()
            {
                sim.trial_receiver = None;
            }
        });
        if previous_receiver != Some(receiver) {
            filter.response.scroll_to_me_animation(
                Some(egui::Align::TOP),
                egui::style::ScrollAnimation::none(),
            );
        }
    }
    for trial in &study.trials {
        let variant = &trial.variants[sim.cursor.variant];
        let row = &variant.summary;
        let receiver_stats = sim
            .trial_receiver
            .and_then(|id| variant.receivers.get(id as usize - 1).copied().flatten());
        if sim.trial_receiver.is_some() && !receiver_stats.is_some_and(|stats| stats.collisions > 0)
        {
            continue;
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(format!(
                "Seed {} · {} / {} on time",
                trial.seed, row.timely, row.eligible
            ));
            if let Some(stats) = receiver_stats.or(row.reception).filter(|stats| stats.eligible() != 0) {
                ui.label(format!(
                    "{} / {} collisions",
                    stats.collisions,
                    stats.eligible()
                ));
            }
            if let Some(receiver) = sim.trial_receiver && !history
                && ui.add_enabled(idle, egui::Button::new("Inspect collisions"))
                    .on_hover_text("Collect and open the collision events at this receiver for the exact seed.")
                    .on_disabled_hover_text("Wait for the current job to finish or choose Stop.").clicked() {
                    sim.inspect_trial(ui.ctx(), study, trial.seed, receiver);
            }
            if !history
                && ui
                    .add_enabled(
                        idle,
                        egui::Button::new(if alternative {
                            "Replay this seed"
                        } else {
                            "Watch this seed"
                        }),
                    )
                    .on_hover_text(
                        "Watch this trial again using its frozen inputs and original seed.",
                    )
                    .on_disabled_hover_text("Wait for the current job to finish or choose Stop.")
                    .clicked()
            {
                sim.watch_trial(ui.ctx(), study, trial.seed);
            }
        });
    }
}

fn paired_collisions(ui: &mut egui::Ui, study: &Study) {
    if study.runs.len() != 2 {
        return;
    }
    let paired = study
        .trials
        .iter()
        .filter(|trial| {
            trial.variants.iter().all(|variant| {
                variant
                    .summary
                    .reception
                    .is_some_and(|stats| stats.eligible() > 0)
            })
        })
        .collect::<Vec<_>>();
    let mut pooled = [ReceptionStats::default(); 2];
    for trial in &paired {
        for (all, stats) in pooled.iter_mut().zip(&trial.variants) {
            if let Some(stats) = stats.summary.reception {
                all.merge(stats);
            }
        }
    }
    ui.horizontal_wrapped(|ui| {
        for (label, stats) in ["Baseline", "Variant"].into_iter().zip(pooled) {
            if let Some(rate) = stats.collision_rate() {
                ui.strong(format!(
                    "{label} · {:.1}% ({}/{})",
                    rate * 100.,
                    stats.collisions,
                    stats.eligible()
                ));
            }
        }
    });
    ui.weak(format!(
        "Collision comparison uses {} of {} matched seeds",
        paired.len(),
        study.trials.len()
    ));
    let Some(local) = &study.local else {
        return;
    };
    let [baseline, variant] = local.cases.as_slice() else {
        return;
    };
    let mut changes = Vec::new();
    for (a, radio) in baseline.project.radios.iter().enumerate() {
        let Ok(b) = variant
            .project
            .radios
            .binary_search_by_key(&radio.id, |entry| entry.id)
        else {
            continue;
        };
        let mut receivers = [ReceptionStats::default(); 2];
        for trial in &paired {
            if let (Some(left), Some(right)) = (
                trial.variants[0].receivers[a],
                trial.variants[1].receivers[b],
            ) && left.eligible() > 0
                && right.eligible() > 0
            {
                receivers[0].merge(left);
                receivers[1].merge(right);
            }
        }
        if let (Some(left), Some(right)) =
            (receivers[0].collision_rate(), receivers[1].collision_rate())
            && left != right
        {
            changes.push((&variant.project.nodes[b].name, (right - left) * 100.));
        }
    }
    changes.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()));
    for (name, delta) in changes.into_iter().take(3) {
        ui.label(format!("{name} · {delta:+.1} percentage points"));
    }
}

fn traffic_type(message: &Recipient) -> &'static str {
    if message.confirmation.is_some() {
        "Direct message"
    } else {
        "Group flood"
    }
}

fn outcome_label(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Timely => "On time",
        Outcome::Late => "Late",
        Outcome::Missed => "Missed",
        Outcome::Censored => "Deadline open",
        Outcome::Unknown => "Unknown",
    }
}

fn outcome_color(ui: &egui::Ui, outcome: Outcome) -> egui::Color32 {
    match outcome {
        Outcome::Timely => ARRIVED,
        Outcome::Late | Outcome::Missed => WARNING,
        Outcome::Censored | Outcome::Unknown => ui.visuals().text_color(),
    }
}

fn selection(
    ui: &mut egui::Ui,
    sim: &mut SimulationState,
    run: &super::super::reports::StudyRun,
    message: usize,
    text: &str,
    hover: &str,
) {
    if ui
        .selectable_label(sim.cursor.packet == message, text)
        .on_hover_text(hover)
        .clicked()
        && sim.cursor.packet != message
    {
        sim.stop_replay();
        sim.cursor.packet = message;
        sim.cursor.row = sim.cursor.preferred_event(run, None);
    }
}

fn ledger(
    ui: &mut egui::Ui,
    sim: &mut SimulationState,
    run: &super::super::reports::StudyRun,
    result: &super::super::reports::RecordedResult,
    name: &impl Fn(u64) -> String,
) {
    let summary = &result.summary;
    if let Some(message) = result.messages.get(sim.cursor.packet) {
        ui.strong(format!(
            "{} → {}",
            name(message.source),
            name(message.recipient)
        ));
    }
    if summary.eligible > 0 {
        ui.heading(
            egui::RichText::new(format!(
                "{} of {} arrived on time",
                summary.timely, summary.eligible
            ))
            .color(if summary.timely > 0 {
                ARRIVED
            } else {
                ui.visuals().text_color()
            }),
        );
        outcome_bar(ui, summary);
    } else {
        ui.heading("No eligible outcomes");
    }
    ui.weak(format!("{} missed · {} late", summary.missed, summary.late));
    if summary.unknown != 0 || summary.censored != 0 {
        ui.label(format!(
            "{} unknown · {} deadlines open",
            summary.unknown, summary.censored
        ))
        .on_hover_text("Unknown and open-deadline outcomes are outside the eligible denominator.");
    }
    if summary.required > 0 {
        ui.label(format!(
            "{} of {} explicit replies on time",
            summary.confirmed, summary.confirmation_eligible
        ))
        .on_hover_text("Delivery and explicit confirmation are counted independently.");
    }
    ui.add_space(5.);
    ui.heading("Messages");
    if result.messages.len() > 8 {
        ui.add(
            egui::TextEdit::singleline(&mut sim.message_query).hint_text("Find message or radio"),
        )
        .on_hover_text("Search the message number, sender or recipient.");
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("traffic_outcomes")
                .selected_text(sim.message_filter.map_or("All outcomes", outcome_label))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut sim.message_filter, None, "All outcomes")
                        .on_hover_text("Show messages of every outcome.");
                    for outcome in [
                        Outcome::Timely,
                        Outcome::Late,
                        Outcome::Missed,
                        Outcome::Censored,
                        Outcome::Unknown,
                    ] {
                        ui.selectable_value(
                            &mut sim.message_filter,
                            Some(outcome),
                            outcome_label(outcome),
                        )
                        .on_hover_text("Show messages with this delivery outcome.");
                    }
                })
                .response
                .on_hover_text("Filter the message ledger by outcome.");
            let mut senders = result.messages.iter().map(|m| m.source).collect::<Vec<_>>();
            senders.sort_unstable();
            senders.dedup();
            if senders.len() > 1 {
                egui::ComboBox::from_id_salt("traffic_sender_filter")
                    .selected_text(sim.sender_filter.map_or_else(|| "All senders".into(), name))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut sim.sender_filter, None, "All senders")
                            .on_hover_text("Show traffic from every sender.");
                        for sender in senders {
                            ui.selectable_value(&mut sim.sender_filter, Some(sender), name(sender))
                                .on_hover_text("Show messages originated by this radio.");
                        }
                    })
                    .response
                    .on_hover_text("Filter by the radio that sent the message.");
            }
        });
    }
    let query = sim.message_query.trim().to_lowercase();
    let mut matches = Vec::new();
    for (i, message) in result.messages.iter().enumerate() {
        if sim
            .message_filter
            .is_some_and(|filter| filter != message.delivery)
            || sim
                .sender_filter
                .is_some_and(|filter| filter != message.source)
            || (!query.is_empty()
                && !format!(
                    "message {} {} {}",
                    i + 1,
                    name(message.source),
                    name(message.recipient)
                )
                .to_lowercase()
                .contains(&query))
        {
            continue;
        }
        matches.push(i);
    }
    if matches.is_empty() {
        ui.label("No messages match these filters.");
        return;
    }
    let row_height = 30.;
    egui::ScrollArea::vertical()
        .id_salt("traffic_messages")
        .auto_shrink([false, true])
        .max_height(198.)
        .show_rows(ui, row_height, matches.len(), |ui, range| {
            for i in range {
                let index = matches[i];
                let message = &result.messages[index];
                let outcome = message
                    .delivered_us
                    .filter(|_| message.delivery == Outcome::Timely)
                    .map_or_else(
                        || outcome_label(message.delivery).to_string(),
                        |delivered| {
                            format!("{:.2} ms", (delivered - message.created_us) as f64 / 1000.)
                        },
                    );
                let label = format!(
                    "Message {} · {} · {outcome}",
                    index + 1,
                    traffic_type(message)
                );
                let color = outcome_color(ui, message.delivery);
                let response = ui
                    .add_sized(
                        [
                            ui.available_width(),
                            row_height - ui.spacing().item_spacing.y,
                        ],
                        egui::Button::selectable(
                            sim.cursor.packet == index,
                            egui::RichText::new(label).color(color),
                        ),
                    )
                    .on_hover_text(format!(
                        "Inspect message {} from {} to {}.",
                        index + 1,
                        name(message.source),
                        name(message.recipient)
                    ));
                if response.clicked() && sim.cursor.packet != index {
                    sim.stop_replay();
                    sim.cursor.packet = index;
                    sim.cursor.row = sim.cursor.preferred_event(run, None);
                }
            }
        });
}

fn outcome_bar(ui: &mut egui::Ui, summary: &Summary) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 5.), egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, 2.5, ui.visuals().faint_bg_color);
    let mut x = rect.left();
    for (value, color) in [
        (summary.timely, ARRIVED),
        (summary.late, egui::Color32::from_rgb(225, 141, 86)),
        (summary.missed, WARNING),
    ] {
        if value == 0 {
            continue;
        }
        let right = (x + rect.width() * (value as f32 / summary.eligible as f32)).min(rect.right());
        ui.painter().rect_filled(
            egui::Rect::from_min_max(egui::pos2(x, rect.top()), egui::pos2(right, rect.bottom())),
            2.5,
            color,
        );
        x = right;
    }
}

fn detail(
    ui: &mut egui::Ui,
    sim: &mut SimulationState,
    study: &Study,
    run: &super::super::reports::StudyRun,
    result: &super::super::reports::RecordedResult,
    name: &impl Fn(u64) -> String,
    history: bool,
) {
    let Some(message) = result.messages.get(sim.cursor.packet) else {
        return;
    };
    let len = sim.cursor.length(run, sim.replay.as_ref());
    let events_help = if history {
        "This report has fewer than two events for this message. Select another message."
    } else if run.truncated || len == 0 {
        "There are fewer than two events. Try Collect events for this message under Show radio events."
    } else {
        "Only one event was recorded. Choose another message to play a sequence."
    };
    if run.collision_receiver.is_none() || sim.replay.is_some() {
        sim.cursor
            .playback_controls(ui, run, sim.replay.as_ref(), events_help);
    }
    if let Some(collision) = sim.cursor.next_collision(run, sim.replay.as_ref())
        && ui
            .small_button("Inspect collision")
            .on_hover_text("Jump to the next recorded collision for this message.")
            .clicked()
    {
        sim.cursor.stop_playback();
        sim.cursor.row = collision;
    }
    ui.horizontal_wrapped(|ui| {
        ui.heading(format!("Message {}", sim.cursor.packet + 1));
        ui.weak(format!(
            "Scheduled at {:.2} ms",
            message.created_us as f64 / 1000.
        ));
    });
    ui.label(format!(
        "{} · {} → {}",
        traffic_type(message),
        name(message.source),
        name(message.recipient)
    ));
    completed_message(ui, message, name);
    let path = sim.cursor.delivery_path(run, sim.replay.as_ref());
    if !path.is_empty() {
        let sites = path.iter().copied().map(name).collect::<Vec<_>>();
        ui.label(format!("Delivery path · {}", sites.join(" → ")));
    } else if !history && message.delivered_us.is_some() {
        ui.weak("Complete delivery path unavailable in retained events.");
    }
    if let Some(event) = sim.cursor.event(run, sim.replay.as_ref()) {
        let radio = event.tx.filter(|&tx| tx != event.actor).map_or_else(
            || name(event.actor),
            |tx| format!("{} → {}", name(tx), name(event.actor)),
        );
        ui.label(format!(
            "Radio event · {:.2} ms · {} · {}",
            event.at as f64 / 1000.,
            radio,
            event.reason
        ));
        if let Some(collision) = &event.collision {
            super::super::simulation::trace::map_legend(ui, true);
            ui.colored_label(
                WARNING,
                format!(
                    "Strongest interferer · {} → {} · {:.2}–{:.2} ms",
                    name(collision.interferer),
                    name(event.actor),
                    collision.start_us as f64 / 1000.,
                    collision.end_us as f64 / 1000.,
                ),
            );
        }
    }
    if result.missing_paths > 0 {
        ui.label(format!(
            "{} directions lack sufficient path evidence.",
            result.missing_paths
        ))
        .on_hover_text(
            "A missing received-power estimate is different from a weak modeled signal.",
        );
    }
    let truncated = sim
        .replay
        .as_ref()
        .filter(|r| r.variant == sim.cursor.variant && r.message == sim.cursor.packet)
        .map_or(run.truncated, |r| r.truncated);
    if truncated {
        ui.colored_label(
            ui.visuals().warn_fg_color,
            "Partial replay · Retained-event limit reached. Outcome counts are complete.",
        );
    }
    if !history
        && run.collision_receiver.is_some()
        && sim.replay.is_none()
        && ui
            .add_enabled(
                sim.replay_job.is_none() && sim.cancel.is_none() && sim.file.is_none(),
                egui::Button::new("Load full message replay"),
            )
            .on_hover_text(
                "Collect the message's send, repeat, collision and delivery events for this seed.",
            )
            .on_disabled_hover_text("Another job is running. Wait for it to finish or choose Stop.")
            .clicked()
    {
        sim.replay_message(ui.ctx(), study);
    }
    egui::CollapsingHeader::new(format!("Show radio events ({len})"))
        .id_salt("traffic_radio_events")
        .show(ui, |ui| {
            if !history
                && run.collision_receiver.is_none()
                && (run.truncated || len == 0)
                && sim.replay.is_none()
                && ui
                    .add_enabled(
                        sim.replay_job.is_none() && sim.cancel.is_none() && sim.file.is_none(),
                        egui::Button::new("Collect events for this message"),
                    )
                    .on_hover_text(
                        "Repeat the original simulation and collect more events for this message.",
                    )
                    .on_disabled_hover_text(
                        "Another job is running. Wait for it to finish or choose Stop.",
                    )
                    .clicked()
            {
                sim.replay_message(ui.ctx(), study);
            }
            sim.cursor.show_events(ui, run, sim.replay.as_ref(), name);
        })
        .header_response
        .on_hover_text(
            "Inspect time, transmitting radios and observed events in the selected message.",
        );
    ui.separator();
    if let Some(stats) = result.summary.reception {
        reception_summary(ui, stats);
    }
    if let Some((id, fraction)) = result
        .nodes
        .iter()
        .filter_map(|node| node.busy_fraction.map(|f| (node.id, f)))
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
    {
        ui.label(format!(
            "Busiest radio · {} · {:.1}%",
            name(id),
            fraction * 100.
        ));
    }
    ui.collapsing("Study settings", |ui| {
        ui.label(&run.settings);
        let summary = &result.summary;
        if summary.latency.arrivals > 1 {
            if let Some(p50) = summary.latency.p50_us {
                ui.label(format!(
                    "Median first delivery · {:.2} ms",
                    p50 as f64 / 1000.
                ));
            }
            if let Some(p95) = summary.latency.p95_us {
                ui.label(format!("95th percentile · {:.2} ms", p95 as f64 / 1000.));
            }
        }
        if let Some(attempts) = summary.attempts {
            ui.label(format!("Send attempts · {attempts}"));
        }
        if let Some(retries) = summary.retries {
            ui.label(format!("Retries · {retries}"));
        }
        ui.weak(format!("Seed {}", study.seed));
        for profile in &run.profiles {
            ui.label(profile);
        }
    })
    .header_response
    .on_hover_text("Inspect the model assumptions, delay statistics and per-radio occupancy.");
}

fn completed_message(ui: &mut egui::Ui, message: &Recipient, name: &impl Fn(u64) -> String) {
    let title = match message.delivery {
        Outcome::Timely => "Delivered before the deadline",
        Outcome::Late => "Delivered after the deadline",
        Outcome::Missed => "Missed the deadline",
        Outcome::Censored => "Deadline was still open",
        Outcome::Unknown => "Delivery uncertain",
    };
    ui.strong(title);
    if let Some(at) = message.delivered_us {
        ui.label(format!(
            "{} received this message {:.2} ms after it was scheduled.",
            name(message.recipient),
            (at - message.created_us) as f64 / 1000.
        ));
    }
    if let Some(outcome) = message.confirmation {
        ui.label(format!("Explicit reply · {}", outcome_label(outcome)));
    }
    match message.attempts {
        Some(0) => {
            ui.label("Scheduled · No send attempt");
        }
        Some(attempts) => {
            ui.weak(format!("Send attempts · {attempts}"));
        }
        None => {
            ui.weak("Send attempts unknown");
        }
    }
}

fn legacy(
    ui: &mut egui::Ui,
    sim: &mut SimulationState,
    run: &super::super::reports::StudyRun,
    name: &impl Fn(u64) -> String,
) {
    if let Some(metrics) = &run.metrics {
        for (title, metric) in [
            "Timely / eligible",
            "Confirmed on time / eligible",
            "Late / missed",
            "Unknown / deadline open",
            "Median delay",
            "95th percentile delay",
            "Attempts",
            "Retries",
            "Busiest radio",
        ]
        .into_iter()
        .zip(metrics)
        {
            ui.label(format!("{title} · {metric}"));
        }
    }
    ui.collapsing("Messages", |ui| {
        egui::ScrollArea::vertical().max_height(160.).show_rows(
            ui,
            24.,
            run.packets.len(),
            |ui, range| {
                for i in range {
                    selection(
                        ui,
                        sim,
                        run,
                        i,
                        &run.packets[i],
                        "Select this historical message.",
                    );
                }
            },
        );
    })
    .header_response
    .on_hover_text("Choose a message from this older report.");
    if run.truncated {
        ui.colored_label(
            ui.visuals().warn_fg_color,
            "Partial replay · Retained-event limit reached.",
        );
    }
    sim.cursor.playback_controls(
        ui,
        run,
        None,
        "This report has fewer than two events for this message. Select another message.",
    );
    ui.collapsing("Show radio events", |ui| {
        sim.cursor.show_events(ui, run, None, name);
    })
    .header_response
    .on_hover_text("Inspect the historical replay.");
    ui.collapsing("Study settings", |ui| {
        ui.label(&run.settings);
        for profile in &run.profiles {
            ui.label(profile);
        }
    })
    .header_response
    .on_hover_text("Inspect original study inputs and per-radio profiles.");
}
