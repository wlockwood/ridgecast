//! Read-only, directional studies on the accepted Link Profile baseline.
use crate::{
    app::{
        LinkEvaluationIdentity, RidgeCastApp,
        link_profile_jobs::{InterferenceJob, ProfileJobToken},
    },
    engine::interference::{
        BackgroundPolicy, CoChannelInterferer, CoChannelScenario, MAX_INTERFERERS,
    },
    graph::{
        models::{NodeId, NodeProfile, NodeType, ResolvedNodeProfile},
        routing::MeshNetwork,
    },
    headless::{
        interference::{LinkScenarioReport, ScenarioRequest},
        link::LinkEvaluationSettings,
    },
};
use BackgroundPolicy::*;

#[derive(Clone, Default, PartialEq)]
pub(super) struct Draft {
    pub reverse: bool,
    pub frequency_mhz: f64,
    pub policy: Option<BackgroundPolicy>,
    pub sources: Vec<(NodeId, f64)>,
}

const POLICIES: [(BackgroundPolicy, &str, &str); 3] = [
    (
        SelectedFloorIncludesInterferers,
        "Floor already includes these sources",
        "Show individual powers without adding them again. Use this if the noise measurement already contains these transmissions.",
    ),
    (
        SelectedFloorExcludesInterferers,
        "Floor excludes these sources",
        "Add each admitted power to the selected floor. Use only if you know these transmissions were absent.",
    ),
    (
        ModeledWithoutOccupancy,
        "Model without shared traffic",
        "Ignore measurements and the shared-band occupancy estimate. Add the selected sources to the modeled background.",
    ),
];

impl Draft {
    pub(super) fn build(
        &self,
        base: &LinkEvaluationIdentity,
        resolve: impl Fn(NodeId) -> Option<ResolvedNodeProfile>,
    ) -> Result<ScenarioRequest, String> {
        let background_policy = self.policy.ok_or("Choose a background before running.")?;
        if self.sources.len() > MAX_INTERFERERS {
            return Err(format!("Select at most {MAX_INTERFERERS} transmitters."));
        }
        if self.sources.is_empty() {
            return Err("Add a named transmitter.".into());
        }
        let frequency_mhz = self.frequency_mhz;
        if !(20.0..=6000.0).contains(&frequency_mhz) {
            return Err("Enter a frequency from 20 through 6000 MHz.".into());
        }
        let (tx, rx) = if self.reverse {
            (&base.target, &base.source)
        } else {
            (&base.source, &base.target)
        };
        if tx.id == rx.id || !base.has_schedulable_inputs() {
            return Err("Refresh the link with two valid endpoints.".into());
        }
        for endpoint in [tx, rx] {
            if endpoint.node_type == NodeType::Marker {
                return Err("A map marker cannot be a radio endpoint.".into());
            }
            crate::headless::query::validate_coordinate(endpoint.lat, endpoint.lon)?;
        }
        let selected = tx
            .radio
            .pair_mhz(rx.radio, frequency_mhz)
            .ok_or("The two radios do not share this channel.")?;
        if selected != frequency_mhz {
            return Err(format!(
                "Requested {frequency_mhz} MHz. This pair is fixed at {selected} MHz. Enter that frequency."
            ));
        }
        let mut interferers = Vec::with_capacity(self.sources.len());
        for &(id, overlap_fraction) in &self.sources {
            if id == tx.id || id == rx.id {
                return Err("Select transmitters other than the two endpoints.".into());
            }
            let transmitter = resolve(id)
                .filter(|n| n.id == id)
                .ok_or_else(|| format!("Missing transmitter #{id}."))?;
            if transmitter.node_type == NodeType::Marker {
                return Err(format!("Remove marker #{id}. Map markers cannot transmit."));
            }
            if !transmitter.radio.follow_peer
                && transmitter.radio.hz(frequency_mhz) != (frequency_mhz * 1e6).round() as u64
            {
                return Err(format!(
                    "Transmitter #{id} is fixed at {} MHz. Select a co-channel source.",
                    transmitter.radio.mhz(frequency_mhz)
                ));
            }
            interferers.push(CoChannelInterferer {
                id: id.to_string(),
                name: transmitter.name.clone(),
                transmitter,
                overlap_fraction,
            });
        }
        let scenario = CoChannelScenario {
            background_policy,
            interferers,
        };
        scenario.validate()?;
        Ok(ScenarioRequest {
            desired_transmitter: tx.clone(),
            receiver: rx.clone(),
            frequency_mhz,
            ambient_noise: base.ambient_noise.clone(),
            settings: LinkEvaluationSettings {
                propagation: base.propagation.clone(),
                land_cover: base.land_cover.clone(),
            },
            scenario,
        })
    }

    pub(super) fn controls(
        &mut self,
        ui: &mut egui::Ui,
        base: &LinkEvaluationIdentity,
        mesh: &MeshNetwork,
    ) -> bool {
        ui.label(format!(
            "A · {} #{}     B · {} #{}",
            base.source.name, base.source.id, base.target.name, base.target.id
        ));
        ui.horizontal_wrapped(|ui| {
            super::window::choice(
                ui,
                &mut self.reverse,
                false,
                "A → B",
                "Evaluate reception at B.",
            );
            super::window::choice(
                ui,
                &mut self.reverse,
                true,
                "B → A",
                "Evaluate reception at A.",
            );
            ui.label("Frequency");
            let frequency = crate::app::ui::mhz_input(&mut self.frequency_mhz)
                .range(20.0..=6_000.0)
                .suffix(" MHz");
            ui.add(frequency).on_hover_text(
                "Fixed radios must match the selected channel. The network stays unchanged.",
            );
        });
        ui.strong("Receiver background");
        for (policy, label, hint) in POLICIES {
            ui.radio_value(&mut self.policy, Some(policy), label)
                .on_hover_text(hint);
        }
        ui.label("Overlap scales admitted power from 0 to 1. All sources transmit simultaneously.");
        let mut remove = None;
        for (i, (id, fraction)) in self.sources.iter_mut().enumerate() {
            ui.push_id(*id, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let name = mesh.get_node(*id).map_or("Missing", |n| n.name.as_str());
                    ui.label(format!("{name} #{id}"));
                    let overlap = egui::DragValue::new(fraction).speed(0.01).max_decimals(6);
                    ui.add(overlap)
                        .on_hover_text("Zero skips this path, 0.5 admits half power.");
                    if ui
                        .button("Remove")
                        .on_hover_text("Remove this source from the study only.")
                        .clicked()
                    {
                        remove = Some(i);
                    }
                });
            });
        }
        if let Some(i) = remove {
            self.sources.remove(i);
        }
        let count = self.sources.len();
        ui.add_enabled_ui(count < MAX_INTERFERERS, |ui| {
            egui::ComboBox::from_id_salt("add-interferer")
                .selected_text(format!("Add transmitter ({count}/{MAX_INTERFERERS})"))
                .show_ui(ui, |ui| {
                    let height = ui.spacing().interact_size.y;
                    egui::ScrollArea::vertical().max_height(220.).show_rows(
                        ui,
                        height,
                        mesh.node_count(),
                        |ui, rows| {
                            for n in mesh.nodes().skip(rows.start).take(rows.len()) {
                                let used = n.id == base.source.id
                                    || n.id == base.target.id
                                    || self.sources.iter().any(|s| s.0 == n.id);
                                if transmitter_button(ui, n, used).clicked() {
                                    self.sources.push((n.id, 1.));
                                    ui.close();
                                    break;
                                }
                            }
                        },
                    );
                })
                .response
                .on_hover_text("Choose a different network transmitter for each source.")
                .on_disabled_hover_text("At most 64 sources may be evaluated.");
        });
        if let Some(message) = if self.policy.is_none() {
            Some("Choose a background before running.")
        } else if self.sources.is_empty() {
            Some("Add a named transmitter.")
        } else {
            None
        } {
            ui.small(message);
        }
        ui.add_enabled(
            self.policy.is_some() && !self.sources.is_empty(),
            egui::Button::new("Run scenario"),
        )
        .on_hover_text("Calculate this snapshot on a worker. Running again replaces pending work.")
        .on_disabled_hover_text("Choose a background and at least one transmitter.")
        .clicked()
    }
}

pub(super) fn transmitter_button(
    ui: &mut egui::Ui,
    node: &NodeProfile,
    used: bool,
) -> egui::Response {
    let marker = node.node_type == NodeType::Marker;
    let label = format!("{} #{}", node.name, node.id);
    let add = egui::Button::new(&label).truncate().frame(false);
    ui.add_enabled(!used && !marker, add)
        .on_hover_text(format!("Add {label} with full overlap."))
        .on_disabled_hover_text(if marker {
            "A map marker is an annotation and cannot transmit."
        } else {
            "Already selected or an endpoint."
        })
}

#[derive(Default)]
pub(super) struct Study {
    pub open: bool,
    baseline: Option<ProfileJobToken>,
    draft: Draft,
    pub(super) job: Option<InterferenceJob>,
    pub(super) result: Option<Box<LinkScenarioReport>>,
    status: String,
}

impl Study {
    // Window::show can render its contents on the frame the user closes it.
    pub(super) fn finish_frame(
        &mut self,
        ctx: &egui::Context,
        terrain: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
        cover: &std::sync::Arc<crate::engine::landcover::LandCoverManager>,
    ) {
        if !self.open {
            self.job = None;
            return;
        }
        let Some(job) = &self.job else { return };
        if let Some(reply) = job.poll(terrain, cover) {
            self.job = None;
            match reply {
                Ok(report) => self.result = Some(report),
                Err(error) => self.status = error,
            }
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }

    pub(super) fn sync(&mut self, current: Option<&ProfileJobToken>) {
        if self.baseline.as_ref() != current {
            self.job = None;
            self.status.clear();
            if let Some(token) = current {
                if self.baseline.as_ref().is_none_or(|old| {
                    old.identity.document_epoch != token.identity.document_epoch
                        || old.identity.source.id != token.identity.source.id
                        || old.identity.target.id != token.identity.target.id
                }) {
                    self.draft = Draft {
                        frequency_mhz: token.identity.frequency_mhz,
                        ..Default::default()
                    };
                    self.result = None;
                }
                self.baseline = Some(token.clone());
            }
        }
    }
}

impl RidgeCastApp {
    pub(super) fn show_profile_interference(&mut self, ctx: &egui::Context, available: bool) {
        let state = &mut self.profile.ui.interference;
        let current = self
            .profile
            .accepted_token
            .as_ref()
            .filter(|_| available && state.open);
        state.sync(current);
        let Some(token) = current else { return };
        egui::Window::new("Co-channel interference (experimental)")
            .open(&mut state.open)
            .default_width(560.)
            .vscroll(true)
            .collapsible(false)
            .show(ctx, |ui| {
                let before = state.draft.clone();
                let run = state.draft.controls(ui, &token.identity, &self.mesh);
                if before != state.draft || run {
                    state.job = None;
                    state.status.clear();
                }
                if run {
                    match state
                        .draft
                        .build(&token.identity, |id| self.mesh.resolve_node(id))
                    {
                        Ok(request) => {
                            state.job = Some(InterferenceJob::start(
                                request,
                                self.terrain_manager.clone(),
                                self.land_cover_manager.clone(),
                                self.population_manager.clone(),
                            ))
                        }
                        Err(error) => state.status = error,
                    }
                }
                if state.job.is_some()
                    && ui
                        .button("Cancel")
                        .on_hover_text("Discard pending work and keep the last completed study.")
                        .clicked()
                {
                    state.job = None;
                    state.status = "Canceled".into();
                }
                if state.job.is_some() {
                    ui.spinner();
                }
                if !state.status.is_empty() {
                    ui.label(&state.status);
                }
                if let Some(report) = state.result.as_deref() {
                    show_report(ui, report);
                }
            });
        state.finish_frame(ctx, &self.terrain_manager, &self.land_cover_manager);
    }
}

pub(super) fn show_report(ui: &mut egui::Ui, report: &LinkScenarioReport) {
    let s = &report.scenario;
    let tx = &report.desired_transmitter;
    let rx = &report.receiver;
    ui.separator();
    ui.strong(format!(
        "Last completed · {} #{} → {} #{} · {} MHz",
        tx.name, tx.id, rx.name, rx.id, report.frequency_mhz
    ));
    ui.label(format!("Desired signal {:.2} dBm", s.desired_signal_dbm));
    ui.columns(2, |columns| {
        columns[0].strong("Original link");
        columns[0].label(format!(
            "Floor {:.2} dBm",
            s.desired_signal_dbm - s.legacy_snr_db
        ));
        columns[0]
            .label(format!("SNR {:.2} dB", s.legacy_snr_db))
            .on_hover_text("Signal-to-noise ratio using the original receiver floor.");
        columns[1].strong("With interference");
        columns[1].label(format!("Background {:.2} dBm", s.selected_background_dbm));
        columns[1].label(s.background_plus_interference_dbm.map_or_else(
            || "Combined power unavailable".into(),
            |p| format!("Combined {p:.2} dBm"),
        ));
        columns[1]
            .label(
                s.sinr_db
                    .map_or_else(|| "SINR unavailable".into(), |p| format!("SINR {p:.2} dB")),
            )
            .on_hover_text("Signal-to-interference-plus-noise ratio at this receiver.");
    });
    if let Some(reason) = &report.legacy_link_unavailable_reason {
        ui.label(format!("Two-way report unavailable · {reason}"));
    }
    for (policy, label, hint) in POLICIES {
        if policy == s.background_policy {
            ui.strong(label).on_hover_text(hint);
        }
    }
    for row in &s.contributions {
        let detail = match (row.received_power_dbm, row.coupled_power_dbm) {
            (Some(p), Some(c)) => format!("received {p:.2} dBm · admitted {c:.2} dBm"),
            _ if row.overlap_fraction == 0. => "no power admitted · path skipped".into(),
            _ => format!(
                "unavailable · {}",
                row.unavailable_reason.as_deref().unwrap_or("missing path")
            ),
        };
        ui.label(format!(
            "{} #{} · overlap {} · {detail}",
            row.name, row.id, row.overlap_fraction
        ));
    }
    ui.small(format!(
        "{} · {} · terrain revision {} · land cover revision {}",
        s.version,
        report.propagation.model.label(),
        report.terrain_data_revision,
        report.land_cover_data_revision
    ));
}
