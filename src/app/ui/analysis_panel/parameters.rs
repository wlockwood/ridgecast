use super::{AnalysisKindUi, AuthoredInputsReply, MAX_ANALYSIS_JSON_BYTES};
use crate::analysis::assumptions::{AnalysisProfile, DirectedLinkAssumption};
use crate::analysis::disjoint::DisjointMode;
use crate::analysis::facilities::Facility;
use crate::analysis::group_outage::{MAX_SELECTED, Membership};
use crate::analysis::jobs::CancellationToken;
use crate::analysis::routing::RouteObjective;
use crate::analysis::sweep::ServiceDirection;
use crate::app::RidgeCastApp;
use eframe::egui;

#[derive(Default)]
pub(super) struct OutageControls {
    pub(super) open: bool,
    version: Option<u64>,
    preview: Option<Result<Membership, String>>,
    loading: Option<std::sync::mpsc::Receiver<Result<Membership, String>>>,
    cancel: CancellationToken,
    selected: std::collections::BTreeSet<String>,
    joint: bool,
}

impl OutageControls {
    /// Stops any preview and returns to the closed default.
    pub(super) fn reset(&mut self) {
        self.cancel.cancel();
        *self = Self::default();
    }
    pub(super) fn selection(&self) -> (Vec<String>, bool) {
        (self.selected.iter().cloned().collect(), self.joint)
    }
    pub(super) fn ready(&self, version: u64) -> bool {
        self.version == Some(version)
            && !self.selected.is_empty()
            && self.preview.as_ref().is_some_and(Result::is_ok)
    }

    fn choices(&mut self, ui: &mut egui::Ui, mesh: &crate::graph::routing::MeshNetwork) {
        let Some(preview) = &self.preview else {
            ui.spinner();
            return;
        };
        let membership = match preview {
            Ok(data) => data,
            Err(message) => {
                ui.colored_label(ui.visuals().error_fg_color, message);
                return;
            }
        };
        ui.label(membership.summary());
        if membership.groups.is_empty() {
            ui.label("Add Risk Groups in the node editor, then reopen this preview.");
            return;
        }
        ui.label(format!(
            "{} of {MAX_SELECTED} dependencies selected. Labels are case-sensitive.",
            self.selected.len()
        ));
        let rows = super::analysis_result_page(
            ui,
            ui.make_persistent_id("outage_preview"),
            membership.groups.len(),
        );
        for (label, members) in membership.groups.iter().skip(rows.start).take(rows.len()) {
            let mut selected = self.selected.contains(label);
            let enabled = selected || self.selected.len() < MAX_SELECTED;
            let title = format!("{label} ({} radios)", members.len());
            let response = ui.add_enabled(enabled,egui::Checkbox::new(&mut selected,title))
                .on_hover_text("Include every listed active member in the incident. Overlapping sites fail only once.")
                .on_disabled_hover_text("Clear a selection before adding another dependency.");
            if response.changed() {
                if selected {
                    self.selected.insert(label.clone());
                } else {
                    self.selected.remove(label);
                }
            }
            if selected {
                ui.push_id(label, |ui| {
                    let range = super::analysis_result_page(
                        ui,
                        ui.make_persistent_id("members"),
                        members.len(),
                    );
                    let names = members[range]
                        .iter()
                        .map(|&id| {
                            mesh.get_node(id).map_or_else(
                                || id.to_string(),
                                |node| format!("{} (#{id})", node.active_name()),
                            )
                        })
                        .collect::<Vec<_>>();
                    ui.label(names.join(", "));
                });
            }
        }
        ui.checkbox(&mut self.joint, "One joint incident")
            .on_hover_text("Remove the union in one scenario. Leave clear for a separate outage row per selected dependency.");
    }
}

impl RidgeCastApp {
    pub(super) fn outage_controls_ui(&mut self, ui: &mut egui::Ui) -> egui::Response {
        let Some(live) = self.ready_service_data() else {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(50));
            return ui.weak(super::readiness::CHECKING_CROPS);
        };
        let version = self.analysis_fingerprint(live);
        let controls = &mut self.analysis.outage;
        if controls.version != Some(version) {
            controls.cancel.cancel();
            *controls = OutageControls {
                open: true,
                version: Some(version),
                ..Default::default()
            };
            let (tx, rx) = std::sync::mpsc::channel();
            controls.loading = Some(rx);
            let mesh = self.mesh.analysis_source_snapshot();
            let cancel = controls.cancel.clone();
            let ctx = ui.ctx().clone();
            std::thread::spawn(move || {
                let data = Membership::preview(&mesh, &cancel).map_err(|e| e.to_string());
                let _ = tx.send(data);
                ctx.request_repaint();
            });
        }
        if let Some(rx) = &controls.loading {
            match rx.try_recv() {
                Ok(result) => controls.preview = Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    controls.preview = Some(Err("Preview stopped. Reopen it to retry.".into()))
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
            if controls.preview.is_some() {
                controls.loading = None;
            }
        }
        let running = self.analysis.running == Some(AnalysisKindUi::GroupOutage);
        ui.add_enabled_ui(!running, |ui| controls.choices(ui, &self.mesh));
        let kind = AnalysisKindUi::GroupOutage;
        let reason = if running {
            Some("An outage study is running.".to_owned())
        } else {
            self.analysis_blocker(kind)
        };
        let button = ui.add_enabled(reason.is_none(), egui::Button::new("Run shared outages"))
            .on_hover_text("Compare against the unchanged network using the current service direction, margin and active hubs.")
            .on_disabled_hover_text(reason.as_deref().unwrap_or_default());
        if let Some(message) = reason {
            ui.weak(message);
        }
        if button.clicked() {
            self.start_analysis(ui.ctx(), kind);
        }
        button
    }
}

/// Payload bit rate of a LoRa configuration, in kbit/s.
///
/// `Rb = SF * (BW / 2^SF) * 4 / (4 + CR)`. Each chirp carries `SF` bits, the
/// symbol rate is `BW / 2^SF`, and forward error correction costs the coding
/// ratio. Computed rather than written as a bare constant so a preset can be
/// checked against the modulation settings on a radio's own screen.
pub(super) fn lora_kbit_per_second(
    spreading_factor: u32,
    bandwidth_khz: f64,
    coding_rate_denominator: u32,
) -> f64 {
    let symbol_rate = bandwidth_khz * 1000.0 / (1u32 << spreading_factor) as f64;
    let coding_ratio = 4.0 / coding_rate_denominator as f64;
    f64::from(spreading_factor) * symbol_rate * coding_ratio / 1000.0
}

/// A named radio configuration and the payload rate it delivers.
pub(super) struct PhyRatePreset {
    pub(super) label: &'static str,
    /// The modulation settings the rate is derived from, shown on hover.
    detail: String,
    pub(super) kbit_per_second: f64,
}

/// Presets covering the stacks RidgeCast is normally used to plan.
///
/// MeshCore and Meshtastic pick opposite trade-offs from the same modulation:
/// MeshCore's narrow, lightly spread channel carries roughly twice the rate of
/// LongFast's wide, heavily spread one, over a shorter usable path.
pub(super) fn phy_rate_presets() -> Vec<PhyRatePreset> {
    vec![
        PhyRatePreset {
            label: "MeshCore default",
            detail: "LoRa SF7, 50 kHz bandwidth, coding rate 4/5 (US default)".to_string(),
            kbit_per_second: lora_kbit_per_second(7, 50.0, 5),
        },
        PhyRatePreset {
            label: "Meshtastic LongFast",
            detail: "LoRa SF11, 250 kHz bandwidth, coding rate 4/5".to_string(),
            kbit_per_second: lora_kbit_per_second(11, 250.0, 5),
        },
        PhyRatePreset {
            label: "APRS 1200 baud",
            detail: "AFSK on 2 m, the usual VHF packet rate. 1200 baud carries 1200 bit/s."
                .to_string(),
            kbit_per_second: 1.2,
        },
        PhyRatePreset {
            label: "APRS 9600 baud",
            detail: "G3RUH FSK, the usual higher-rate packet mode. 9600 baud carries 9600 bit/s."
                .to_string(),
            kbit_per_second: 9.6,
        },
        PhyRatePreset {
            label: "Unknown",
            detail: "Report throughput as Not available rather than assuming a rate.".to_string(),
            kbit_per_second: 0.0,
        },
    ]
}

/// The rate a fresh session assumes: MeshCore's US default modulation, matching
/// this application's default 910.525 MHz network frequency.
pub(super) fn default_phy_rate_kbps() -> f64 {
    lora_kbit_per_second(7, 50.0, 5)
}

impl RidgeCastApp {
    /// Reloads the window's parameters when the mesh's saved analysis profile changed behind it
    /// (e.g. undo/redo or loading a network), cancelling any run. An invalid saved profile is
    /// reported and leaves the current parameters alone.
    pub(super) fn sync_analysis_profile(&mut self) {
        if self.analysis.restored_profile == self.mesh.config.analysis_profile {
            return;
        }
        self.cancel_analysis();
        let saved = self.mesh.config.analysis_profile.clone();
        let profile = saved.clone().unwrap_or_else(|| AnalysisProfile {
            phy_rate_bps: Some(default_phy_rate_kbps() * 1000.0),
            ..Default::default()
        });
        if let Err(error) = profile.validate() {
            self.analysis.error = Some(error);
            return;
        }
        self.analysis.minimum_margin_db = profile.minimum_margin_db;
        self.analysis.direction = profile.direction;
        self.analysis.objective = profile.objective;
        self.analysis.disjoint_mode = profile.disjoint_mode;
        self.analysis.phy_rate_kbps = profile.phy_rate_bps.unwrap_or(0.0) / 1000.0;
        self.analysis.latency_ms_per_hop = profile.latency_ms_per_hop;
        self.analysis.exact_contention = profile.exact_contention;
        self.analysis.sweep_articulation_only = profile.sweep_articulation_only;
        self.analysis.profile_name = profile.name;
        self.analysis.candidate_weights = profile.candidate_weights;
        self.analysis.restored_profile = saved;
    }

    pub(super) fn service_repair_ui(&mut self, ui: &mut egui::Ui) -> egui::Response {
        let radios = || {
            self.mesh
                .nodes()
                .filter(|n| crate::analysis::readiness::participant(n))
        };
        let count = radios().count();
        let range = self.coverage_settings.range_m;
        let radius = self.coverage_settings.hex_resolution_m;
        ui.label(format!(
            "Two-way service · {count} radios · {radius:.0} m requested cell radius"
        ));
        ui.collapsing("Preview sites and ranges", |ui| {
            ui.label(
                "Full range around each enabled radio, including hidden sites. \
                 Overlaps are evaluated together.",
            );
            let height = ui.text_style_height(&egui::TextStyle::Body);
            egui::ScrollArea::vertical()
                .max_height(145.)
                .show_rows(ui, height, count, |ui, rows| {
                    for n in radios().skip(rows.start).take(rows.len()) {
                        let extent = n.coverage_range_m.unwrap_or(range);
                        let label = format!(
                            "{} [{}]{} · {:.5}, {:.5} · {:.0} m",
                            n.active_name(),
                            n.id,
                            if n.hidden { " (hidden)" } else { "" },
                            n.lat, n.lon, extent,
                        );
                        ui.add(egui::Label::new(&label).truncate()).on_hover_text(label);
                    }
                });
        })
        .header_response
        .on_hover_text("Review every participating radio and its location and range, including individual overrides.");
        let blocker = self.repair_blocker();
        let solve = ui.horizontal_wrapped(|ui| {
            let response = ui
                .add_enabled(blocker.is_none(), egui::Button::new("Solve together"))
                .on_hover_text(
                    "Calculate full two-way coverage for all enabled radios on a worker. \
                     Keeps the map, selection and settings unchanged. Re-run your analysis after completion.",
                )
                .on_disabled_hover_text(blocker.unwrap_or_default());
            if response.clicked() {
                self.start_service_repair(ui.ctx());
            }
            if self.repairing_service()
                && ui.button("Cancel solve")
                    .on_hover_text("Discard this calculation and keep the previous accepted coverage and analysis.")
                    .clicked()
            {
                self.cancel_service_repair();
            }
            response
        }).inner;
        if !self.analysis.repair.status.is_empty() {
            ui.weak(&self.analysis.repair.status);
        }
        solve
    }

    /// The collapsible Assumptions section. Any change to the profile is stored on the mesh as one
    /// undoable settings change, saved, and cancels a running analysis, since its result would no
    /// longer match the assumptions shown. Authored-input editing and import run on worker
    /// threads (including the native file picker) so they never block the UI.
    pub(super) fn analysis_parameters_ui(&mut self, ui: &mut egui::Ui) {
        self.sync_analysis_profile();
        self.service_repair_ui(ui);
        let experimental = self.experimental_enabled();
        if experimental {
            ui.collapsing("Route Coverage (experimental)", |ui| self.route_controls(ui))
                .header_response
                .on_hover_text("Measure two-way service and continuous gaps along an imported line or a planned drive.");
        }
        ui.collapsing("Polygon Service Area", |ui| self.area_controls(ui))
            .header_response
            .on_hover_text("Measure local two-way service inside an imported polygon layer.");
        if experimental {
            if ui
                .add(crate::app::ui::selection_button(
                    self.analysis.outage.open,
                    "Shared Dependency Outages (experimental)",
                ))
                .on_hover_text(
                    "Preview active members of the same power feed, tower or other dependency.",
                )
                .clicked()
            {
                if self.analysis.outage.open {
                    self.analysis.outage.reset();
                } else {
                    self.analysis.outage.open = true;
                }
            }
            if self.analysis.outage.open {
                self.outage_controls_ui(ui);
            }
        }
        if experimental {
            ui.collapsing("Repeater coordination (experimental)",|ui|{
                ui.add(crate::app::ui::drag_value(&mut self.analysis.repeater_fallback_km).range(0.1..=2000.).speed(0.5).suffix(" km fallback")).on_hover_text("Maximum separation for a proximity warning when either site has no directional coverage. This only affects the next check.");
                if ui.button("Repeater Conflicts").on_hover_text("Check enabled repeaters on common input or output frequencies. Grid evidence uses the current network frequency.").clicked(){
                    self.start_analysis(ui.ctx(),super::AnalysisKindUi::RepeaterConflicts);
                }
            }).header_response.on_hover_text("Set proximity fallback and check co-channel repeater records.");
        }
        if experimental {
            ui.collapsing("Regional radio checks (experimental)", |ui| {
                ui.label("Advisory — verify with your regulator");
                crate::app::ui::radio::selector(ui);
                if ui.button("Run Radio Checks").on_hover_text("Use these rules for all active radios. With current links and one destination selected, compare minimum transmissions to the configured hop limits.").clicked(){
                    self.start_analysis(ui.ctx(),super::AnalysisKindUi::RadioCheck);
                }
            }).header_response.on_hover_text("Choose a session-only regulatory screen shared with node editors and run the network-wide report.");
        }
        let before_profile = self.analysis.profile();
        let before = crate::app::NetworkSettings::capture(&self.mesh);
        egui::CollapsingHeader::new("Assumptions")
            .default_open(false)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Saved profile name:");
                    ui.text_edit_singleline(&mut self.analysis.profile_name).on_hover_text("Saved with this network; result assumptions identify this profile.");
                });
                let mut latency_known=self.analysis.latency_ms_per_hop.is_some();
                if ui.checkbox(&mut latency_known,"Explicit uniform delay (ms/hop)").on_hover_text("Override system LoRa timing. Directed delays have first priority. Without either source, a hop with unknown delay is excluded from latency routing.").changed() {
                    self.analysis.latency_ms_per_hop=latency_known.then_some(1.0);
                }
                if let Some(delay)=&mut self.analysis.latency_ms_per_hop {
                    ui.add(crate::app::ui::drag_value(delay).range(0.0..=1_000_000.0).suffix(" ms/hop")).on_hover_text("Authored delay assumption, without queueing or MAC prediction. Directed measured/assumed values override this fallback.");
                }
                crate::app::ui::numeric_field(
                    ui,
                    "Minimum link margin",
                    crate::app::ui::number_input(&mut self.analysis.minimum_margin_db, -10.0..=40.0, 0.5, "dB"),
                    "Links below this fade margin are treated as unusable by every analysis.",
                );

                ui.horizontal(|ui| {
                    ui.label("Service requires:");
                    for (value, label, tooltip) in [
                        (
                            ServiceDirection::TwoWay,
                            "Two-way",
                            "Require paths in both uplink and downlink directions between site and backbone.",
                        ),
                        (
                            ServiceDirection::Downlink,
                            "Downlink",
                            "Require paths from backbone hub to remote site (downlink only).",
                        ),
                        (
                            ServiceDirection::Uplink,
                            "Uplink",
                            "Require paths from remote site to backbone hub (uplink only).",
                        ),
                    ] {
                        ui.radio_value(&mut self.analysis.direction, value, label)
                            .on_hover_text(tooltip);
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Assumed PHY rate:").on_hover_text(
                        "RidgeCast predicts a fade margin, not a modulation rate, so every \
                             throughput figure rests on this assumption and says so. Set it to \
                             zero to have throughput report Not available instead.",
                    );
                    ui.add(
                        crate::app::ui::drag_value(&mut self.analysis.phy_rate_kbps)
                            .speed(0.05)
                            .range(0.0..=1000.0)
                            .max_decimals(2)
                            .suffix(" kbit/s"),
                    )
                    .on_hover_text("Assumed physical layer data rate for throughput estimation. Set to zero to disable throughput reporting.");
                    egui::ComboBox::from_id_salt("phy_rate_preset")
                        .selected_text("Presets")
                        .show_ui(ui, |ui| {
                            for preset in phy_rate_presets() {
                                let label = if preset.kbit_per_second > 0.0 {
                                    format!(
                                        "{} — {:.2} kbit/s",
                                        preset.label, preset.kbit_per_second
                                    )
                                } else {
                                    preset.label.to_string()
                                };
                                if ui
                                    .selectable_label(false, label)
                                    .on_hover_text(&preset.detail)
                                    .clicked()
                                    {
                                        self.analysis.phy_rate_kbps = preset.kbit_per_second;
                                        ui.close();
                                    }
                            }
                        })
                        .response
                        .on_hover_text("Choose a documented radio PHY rate assumption; directed overrides take precedence.");
                });

                ui.horizontal(|ui| {
                    ui.label("Route objective:");
                    if self.analysis.running == Some(AnalysisKindUi::BestPaths)
                        || self.analysis.outcome_kind == Some(AnalysisKindUi::BestPaths)
                    {
                        for (value, label, tooltip) in [
                            (
                                RouteObjective::FewestHops,
                                "Fewest hops",
                                "Minimize the number of links along the path.",
                            ),
                            (
                                RouteObjective::HighestReliability,
                                "Most reliable",
                                "Maximize the product of modeled link success probabilities. These are assumptions based on signal margin, not measured packet delivery rates.",
                            ),
                        ] {
                            ui.radio_value(&mut self.analysis.objective, value, label)
                                .on_hover_text(tooltip);
                        }
                    } else {
                        for (value, label, tooltip) in [
                            (
                                RouteObjective::FewestHops,
                                "Fewest hops",
                                "Minimize the number of links along the path.",
                            ),
                            (
                                RouteObjective::HighestBottleneckMargin,
                                "Best margin",
                                "Maximize the worst (bottleneck) link fade margin along the route.",
                            ),
                            (
                                RouteObjective::HighestReliability,
                                "Most reliable",
                                "Maximize the product of modeled link success probabilities. These are assumptions based on signal margin, not measured packet delivery rates.",
                            ),
                            (
                                RouteObjective::LowestLatency,
                                "Lowest latency",
                                "Minimize total hop delay. Uses directed delays, then the explicit uniform delay, then LoRa transmission time plus extra delay.",
                            ),
                        ] {
                            ui.radio_value(&mut self.analysis.objective, value, label)
                                .on_hover_text(tooltip);
                        }
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Independence:");
                    for (value, label, tooltip) in [
                        (
                            DisjointMode::Node,
                            "Node-disjoint",
                            "Paths share no intermediate nodes (strongest topological independence; implies edge-disjoint).",
                        ),
                        (
                            DisjointMode::Edge,
                            "Edge-disjoint",
                            "Paths share no links, but may pass through common intermediate nodes.",
                        ),
                        (
                            DisjointMode::Risk,
                            "Risk-disjoint",
                            "Paths share no common risk groups (e.g. shared towers, power grids, or common causes of failure).",
                        ),
                    ] {
                        ui.radio_value(&mut self.analysis.disjoint_mode, value, label)
                            .on_hover_text(tooltip);
                    }
                });

                if experimental {
                    ui.checkbox(
                        &mut self.analysis.sweep_articulation_only,
                        "Fast N-1 sweep (experimental)",
                    )
                    .on_hover_text("Test backbone sites and articulation points when every accepted link between enabled sites works both ways. With one-way links, test every enabled site.");
                }
                ui.checkbox(
                    &mut self.analysis.exact_contention,
                    "Throughput: exact contention mode",
                )
                .on_hover_text(
                    "Use a more detailed check of which links compete for airtime. RidgeCast uses the standard estimate if the hop or time limit is reached.",
                );
                ui.separator();
                ui.label("Legacy single-site ranking uses equal weights by default. Coverage and population measure the site's own extra footprint.")
                    .on_hover_text(crate::analysis::candidates::LEGACY_RANKING_HELP);
                for (name,value) in [("Coverage",&mut self.analysis.candidate_weights.coverage),("Population",&mut self.analysis.candidate_weights.population),
                    ("Resilience",&mut self.analysis.candidate_weights.resilience),("Independent routes",&mut self.analysis.candidate_weights.routes),("Facilities",&mut self.analysis.candidate_weights.facilities)] {
                    ui.horizontal(|ui| {ui.label(name);ui.add(crate::app::ui::drag_value(value).range(0.0..=100.0).speed(0.1)).on_hover_text("Weight for this normalized planning result. Zero excludes it from the composite; the underlying results are estimates, not field measurements.");});
                }
                for (key,label,value) in [("candidate_source","Route gain source",&mut self.analysis.candidate_route_source),("candidate_destination","Route gain destination",&mut self.analysis.candidate_route_destination)] {
                    egui::ComboBox::from_id_salt(key).selected_text(format!("{label}: {}",value.map(|id|id.to_string()).unwrap_or_else(||"None".into())))
                        .show_ui(ui,|ui| {
                            ui.selectable_value(value,None,"None").on_hover_text("Omit the independent-route score dimension.");
                            for node in self.mesh.nodes().filter(|node|node.enabled&&node.node_type!=crate::graph::models::NodeType::Marker) {
                                ui.selectable_value(value,Some(node.id),node.active_name()).on_hover_text("Fixed noncandidate endpoint for exact node-disjoint route gain.");
                            }
                        }).response.on_hover_text("Route gain is evaluated for this fixed pair when candidates are added one at a time.");
                }
                if ui
                    .add_enabled(
                        self.analysis.input_import_rx.is_none(),
                        egui::Button::new("Edit directed inputs and facility inventory"),
                    ).on_disabled_hover_text("Finish importing or validating inputs before editing.")
                    .on_hover_text("Edit JSON for individual link directions and locations whose service you track.")
                    .clicked()
                {
                    let epoch = self.network_document.epoch;
                    let revision = self.network_document.revision;
                    let links = self.mesh.config.directed_link_assumptions.clone();
                    let facilities = self.mesh.config.facilities.clone();
                    let (tx, rx) = std::sync::mpsc::channel();
                    self.analysis.input_import_rx = Some(rx);
                    let cancel = CancellationToken::new();
                    self.analysis.input_import_cancel = Some(cancel.clone());
                    let context = ui.ctx().clone();
                    std::thread::spawn(move || {
                        let result = (|| {
                            cancel.check().map_err(|error| error.to_string())?;
                            let links = serde_json::to_string_pretty(&links)
                                .map_err(|error| error.to_string())?;
                            cancel.check().map_err(|error| error.to_string())?;
                            let facilities = serde_json::to_string_pretty(&facilities)
                                .map_err(|error| error.to_string())?;
                            cancel.check().map_err(|error| error.to_string())?;
                            if links.len() > MAX_ANALYSIS_JSON_BYTES
                                || facilities.len() > MAX_ANALYSIS_JSON_BYTES
                            {
                                return Err(format!(
                                    "Analysis editor text exceeds {} MiB; edit bounded inputs through MCP instead.",
                                    MAX_ANALYSIS_JSON_BYTES / (1024 * 1024)
                                ));
                            }
                            Ok(AuthoredInputsReply::Editor {
                                links: links.into(),
                                facilities: facilities.into(),
                            })
                        })();
                        let _ = tx.send((epoch, revision, result));
                        context.request_repaint();
                    });
                }
                if ui
                    .add_enabled(
                        self.analysis.input_import_rx.is_none(),
                        egui::Button::new("Import facility JSON file…"),
                    ).on_disabled_hover_text("Wait for the current input task to finish before selecting another file.")
                    .on_hover_text("Replace the facility inventory with a JSON file. You can undo the import.")
                    .clicked()
                {
                    let epoch = self.network_document.epoch;
                    let revision = self.network_document.revision;
                    let links = self.mesh.config.directed_link_assumptions.clone();
                    let (tx, rx) = std::sync::mpsc::channel();
                    self.analysis.input_import_rx = Some(rx);
                    let cancel = CancellationToken::new();
                    self.analysis.input_import_cancel = Some(cancel.clone());
                    let context = ui.ctx().clone();
                    std::thread::spawn(move || {
                        let result = (|| {
                            cancel.check().map_err(|error| error.to_string())?;
                            let path = rfd::FileDialog::new()
                                .add_filter("Facility JSON", &["json"])
                                .pick_file()
                                .ok_or("Facility import canceled.")?;
                            cancel.check().map_err(|error| error.to_string())?;
                            use std::io::Read;
                            let mut text = String::new();
                            std::fs::File::open(path)
                                .map_err(|error| error.to_string())?
                                .take(MAX_ANALYSIS_JSON_BYTES as u64 + 1)
                                .read_to_string(&mut text)
                                .map_err(|error| error.to_string())?;
                            if text.len() > MAX_ANALYSIS_JSON_BYTES {
                                return Err(format!(
                                    "Facility JSON exceeds {} MiB",
                                    MAX_ANALYSIS_JSON_BYTES / (1024 * 1024)
                                ));
                            }
                            let facilities = crate::analysis::facilities::import_json(&text)?;
                            cancel.check().map_err(|error| error.to_string())?;
                            Ok(AuthoredInputsReply::Applied {
                                links,
                                facilities: Some(facilities.into()),
                            })
                        })();
                        let _ = tx.send((epoch, revision, result));
                        context.request_repaint();
                    });
                }
                if self.analysis.input_import_rx.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Preparing or validating authored inputs…");
                        if ui
                            .button("Cancel input operation")
                            .on_hover_text("Cancel this operation. A native file picker must finish before another input worker can start.")
                            .clicked()
                            && let Some(cancel) = &self.analysis.input_import_cancel
                        {
                            cancel.cancel();
                        }
                    });
                }
                if self.analysis.editing_inputs && self.analysis.input_import_rx.is_none() {
                    ui.label("Directed-link assumptions (JSON array, bit/s and ms):");
                    ui.add(
                        egui::TextEdit::multiline(std::sync::Arc::<String>::make_mut(
                            &mut self.analysis.link_inputs_json,
                        ))
                        .desired_rows(6)
                        .code_editor(),
                    )
                    .on_hover_text("Each direction is independent. [] removes all overrides; omitted fields use global fallbacks. Radio labels are scoped by node.");
                    ui.label("Facilities (JSON array; null means inventory unavailable):");
                    ui.add(
                        egui::TextEdit::multiline(std::sync::Arc::<String>::make_mut(
                            &mut self.analysis.facility_inputs_json,
                        ))
                        .desired_rows(6)
                        .code_editor(),
                    )
                    .on_hover_text("GraphNode uses attached node reachability. RFPoint needs receiver settings and same-site forward/reverse margin checks.");
                    if ui
                        .add_enabled(
                            self.analysis.input_import_rx.is_none(),
                            egui::Button::new("Validate and apply authored inputs"),
                        ).on_disabled_hover_text("Wait for the current input task to finish before applying changes.")
                        .on_hover_text("Validate on a worker, preserve old values on errors, and record a single undoable change.")
                        .clicked()
                    {
                        let links = self.analysis.link_inputs_json.clone();
                        let facilities = self.analysis.facility_inputs_json.clone();
                        let epoch = self.network_document.epoch;
                        let revision = self.network_document.revision;
                        let ids = self
                            .mesh
                            .nodes()
                            .map(|node| node.id)
                            .collect::<std::collections::HashSet<_>>();
                        let (tx, rx) = std::sync::mpsc::channel();
                        self.analysis.input_import_rx = Some(rx);
                        let ctx = ui.ctx().clone();
                        let cancel = CancellationToken::new();
                        self.analysis.input_import_cancel = Some(cancel.clone());
                        std::thread::spawn(move || {
                            let result = (|| {
                                cancel.check().map_err(|error| error.to_string())?;
                                if links.len() > MAX_ANALYSIS_JSON_BYTES
                                    || facilities.len() > MAX_ANALYSIS_JSON_BYTES
                                {
                                    return Err(format!(
                                        "analysis JSON exceeds {} MiB",
                                        MAX_ANALYSIS_JSON_BYTES / (1024 * 1024)
                                    ));
                                }
                                let links: Vec<DirectedLinkAssumption> =
                                    serde_json::from_str(&links)
                                        .map_err(|e| format!("directed inputs: {e}"))?;
                                if links.len() > 100_000 {
                                    return Err("directed assumptions are limited to 100000 pairs".into());
                                }
                                let mut pairs = std::collections::HashSet::new();
                                for link in &links {
                                    link.validate()?;
                                    if !ids.contains(&link.source_id)
                                        || !ids.contains(&link.target_id)
                                        || !pairs.insert((link.source_id, link.target_id))
                                    {
                                        return Err("directed inputs need unique pairs of existing nodes".into());
                                    }
                                }
                                let facilities: Option<Vec<Facility>> =
                                    serde_json::from_str(&facilities)
                                        .map_err(|e| format!("facility inputs: {e}"))?;
                                if let Some(inventory) = &facilities {
                                    crate::analysis::facilities::validate_inventory(inventory)?;
                                }
                                cancel.check().map_err(|error| error.to_string())?;
                                Ok(AuthoredInputsReply::Applied {
                                    links: links.into(),
                                    facilities: facilities.map(Into::into),
                                })
                            })();
                            let _ = tx.send((epoch, revision, result));
                            ctx.request_repaint();
                        });
                    }
                }
            })
            .header_response
            .on_hover_text("Configure routing objectives, PHY data rates, fade margins, and analysis parameters.");
        let after_profile = self.analysis.profile();
        if after_profile != before_profile {
            self.mesh.config.analysis_profile = Some(after_profile.clone());
            self.analysis.restored_profile = Some(after_profile);
            self.push_command(crate::app::NetworkCommand::SettingsChanged {
                before,
                after: crate::app::NetworkSettings::capture(&self.mesh),
            });
            self.cancel_analysis();
            self.save_network();
        }
    }
}
