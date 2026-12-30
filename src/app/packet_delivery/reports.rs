//! CSV and JSON exports for Packet Delivery results.

use super::PacketDeliveryScope;
use super::worker::WorkerInputs;
use crate::analysis::builder::SuccessProbabilityModel;
use crate::analysis::packet_delivery::{
    HexRelayMethod, HexelDeliverySummary, PacketOriginInput, PointDeliveryOutcome,
    RelayReachabilityResult,
};
use crate::engine::ambient_noise::AmbientNoiseConfig;
use crate::engine::landcover::LandCoverConfig;
use crate::engine::propagation::PropagationSettings;
use crate::graph::models::{NodeId, ResolvedNodeProfile};
use serde::Serialize;

pub(crate) fn build_csv_report(
    reachability: &RelayReachabilityResult,
    point_outcome: Option<&PointDeliveryOutcome>,
    hex_summary: Option<&HexelDeliverySummary>,
) -> String {
    let mut out = String::new();
    out.push_str("section,name,node_id,can_relay,direct_margin_db,direct_p0_pct,total_rx_pct,min_hops,link_prob_pct,contribution_pct,hexels_covered,exact_reachability\n");
    for row in &reachability.node_rows {
        let margin = row
            .direct_margin_db
            .map_or_else(String::new, |m| format!("{m:.2}"));
        let hops = row
            .best_hop_count
            .map_or_else(String::new, |h| h.to_string());
        out.push_str(&format!(
            "node,{},{},{},{},{:.2},{:.2},{},,,,{}\n",
            csv_escape(&row.display_name),
            row.node_id,
            row.can_relay,
            margin,
            row.direct_ingress_prob * 100.0,
            row.total_rx_prob * 100.0,
            hops,
            row.exact_reachability,
        ));
    }
    if let Some(pt) = point_outcome {
        for r in &pt.repeater_rows {
            let margin = r
                .tx_margin_db
                .map_or_else(String::new, |m| format!("{m:.2}"));
            out.push_str(&format!(
                "point_repeater,{},{},true,{},,{:.2},,{:.2},{:.2},,\n",
                csv_escape(&r.display_name),
                r.node_id,
                margin,
                r.repeater_rx_prob * 100.0,
                r.link_prob * 100.0,
                r.combined_contribution * 100.0
            ));
        }
    }
    if let Some(hex) = hex_summary {
        for r in &hex.repeater_summaries {
            out.push_str(&format!(
                "hex_repeater,{},{},true,,,{:.2},,,{:.2},{},\n",
                csv_escape(&r.display_name),
                r.node_id,
                r.repeater_rx_prob * 100.0,
                r.mean_contribution * 100.0,
                r.hexels_covered
            ));
        }
    }
    out
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

#[derive(Serialize)]
struct JsonReport<'a> {
    scope: String,
    origin_name: String,
    origin_coords: (f64, f64),
    origin_tx_power_dbm: f64,
    origin_gain_dbi: f64,
    origin_height_agl_m: f64,
    target_point: Option<(f64, f64, String)>,
    topology_revision: u64,
    frequency_mhz: f64,
    minimum_margin_db: f32,
    minimum_success_prob: f32,
    hop_probability_model: String,
    exact_graph: bool,
    assumptions: JsonAssumptions<'a>,
    duration_ms: u64,
    warnings: Vec<String>,
    point_combined_prob: Option<f64>,
    point_via_repeaters_prob: Option<f64>,
    point_direct_prob: Option<f64>,
    point_exact_reachability: Option<bool>,
    hex_total_evaluated: Option<usize>,
    hex_reached: Option<usize>,
    hex_mean_prob_all: Option<f64>,
    hex_mean_prob_reached: Option<f64>,
    hex_median_prob: Option<f64>,
    hex_unavailable: Option<usize>,
    nodes: Vec<JsonNodeRow>,
}

#[derive(Serialize)]
struct JsonAssumptions<'a> {
    direction: &'static str,
    final_delivery_model: &'static str,
    hop_model: SuccessProbabilityModel,
    origin_node_id: Option<NodeId>,
    target_node_id: Option<NodeId>,
    origin_radio: &'a ResolvedNodeProfile,
    target_radio: &'a ResolvedNodeProfile,
    target_radio_source: &'static str,
    include_direct_path: Option<bool>,
    target_circle: Option<(f64, f64, f64)>,
    requested_grid_radius_m: Option<f64>,
    effective_grid_radius_m: Option<f64>,
    default_coverage_range_m: Option<f64>,
    propagation: &'a PropagationSettings,
    land_cover: &'a LandCoverConfig,
    ambient_noise: &'a AmbientNoiseConfig,
}

#[derive(Serialize)]
struct JsonNodeRow {
    node_id: NodeId,
    name: String,
    can_relay: bool,
    direct_ingress_prob: f32,
    total_rx_prob: f32,
    best_hop_count: Option<usize>,
    exact_reachability: bool,
}

pub(super) fn build_json_report(
    inputs: &WorkerInputs,
    reachability: &RelayReachabilityResult,
    point_outcome: Option<&PointDeliveryOutcome>,
    hex_summary: Option<&HexelDeliverySummary>,
    warnings: &[String],
    duration_ms: u64,
) -> String {
    let config = &inputs.config;
    let point_scope = config.scope == PacketDeliveryScope::SingleTargetPoint;
    let report = JsonReport {
        scope: config.scope.label().to_string(),
        origin_name: config.origin.display_name().to_string(),
        origin_coords: config.origin_coords,
        origin_tx_power_dbm: config.origin_tx_power_dbm,
        origin_gain_dbi: config.origin_gain_dbi,
        origin_height_agl_m: config.origin_height_agl_m,
        target_point: config.target_point.clone(),
        topology_revision: config.topology_revision,
        frequency_mhz: config.frequency_mhz,
        minimum_margin_db: config.minimum_margin_db,
        minimum_success_prob: config.minimum_success_prob,
        hop_probability_model: config.prob_model.describe(),
        exact_graph: reachability.exact_graph,
        assumptions: JsonAssumptions {
            direction: "one_way",
            final_delivery_model: if point_scope {
                "shared_link_conditioning"
            } else {
                match hex_summary.map(|hex| hex.relay_method) {
                    Some(HexRelayMethod::Sampled { .. }) => "sampled_joint_relay_outcomes_2048",
                    Some(HexRelayMethod::Enumerated) => "exact_joint_relay_outcomes",
                    Some(HexRelayMethod::Individual) => "individual_relay_marginals",
                    None => "unavailable",
                }
            },
            hop_model: config.prob_model,
            origin_node_id: match config.origin {
                PacketOriginInput::ExistingNode { node_id, .. } => Some(node_id),
                PacketOriginInput::VirtualMapPoint { .. } => None,
            },
            target_node_id: config.target_node_id,
            origin_radio: &inputs.origin_resolved,
            target_radio: inputs
                .target_point_resolved
                .as_ref()
                .unwrap_or(&inputs.coverage_test_receiver),
            target_radio_source: if config.target_node_id.is_some() {
                "existing_node"
            } else if config.used_coverage_test_radio {
                "coverage_test_radio"
            } else {
                "custom"
            },
            include_direct_path: point_scope.then_some(config.include_direct_path),
            target_circle: config.circle,
            requested_grid_radius_m: config.requested_grid_radius_m,
            effective_grid_radius_m: hex_summary.map(|hex| hex.grid_resolution_m),
            default_coverage_range_m: (!point_scope).then_some(config.coverage_range_m),
            propagation: &config.propagation,
            land_cover: &config.land_cover,
            ambient_noise: &config.ambient_noise,
        },
        duration_ms,
        warnings: warnings.to_vec(),
        point_combined_prob: point_outcome.map(|p| p.combined_prob),
        point_via_repeaters_prob: point_outcome.map(|p| p.prob_via_repeaters),
        point_direct_prob: point_outcome.and_then(|p| p.direct_prob),
        point_exact_reachability: point_outcome.map(|p| p.exact_point_reachability),
        hex_total_evaluated: hex_summary.map(|h| h.total_evaluated_hexes),
        hex_reached: hex_summary.map(|h| h.reached_hexes),
        hex_mean_prob_all: hex_summary.map(|h| h.mean_prob_all),
        hex_mean_prob_reached: hex_summary.and_then(|h| h.mean_prob_reached),
        hex_median_prob: hex_summary.and_then(|h| h.median_prob_all),
        hex_unavailable: hex_summary.map(|h| h.bands.unavailable_offline),
        nodes: reachability
            .node_rows
            .iter()
            .map(|row| JsonNodeRow {
                node_id: row.node_id,
                name: row.display_name.clone(),
                can_relay: row.can_relay,
                direct_ingress_prob: row.direct_ingress_prob,
                total_rx_prob: row.total_rx_prob,
                best_hop_count: row.best_hop_count,
                exact_reachability: row.exact_reachability,
            })
            .collect(),
    };
    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string())
}

// Study files are redacted. Old reports can still be inspected with their
// original summary and replay. Only the local handle knows the project.
use super::simulation::{
    PreparedCase,
    trace::{Event, delivery_paths},
};
use crate::analysis::jobs::CancellationToken;
use ridgecast_engine::simulation::{
    SimulationReport,
    profiles::RADIO,
    report::{NodeStats, ReceptionStats, Recipient, Summary},
    scenario::bounded,
};
use serde::Deserialize;
use std::sync::Arc;

pub(super) struct LocalStudy {
    pub cases: Vec<Arc<PreparedCase>>,
    pub trace_rows: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Study {
    pub schema: u16,
    pub seed: u64,
    #[serde(deserialize_with = "bounded::<_, _, 2>")]
    pub runs: Vec<StudyRun>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "bounded::<_, _, 8>"
    )]
    pub trials: Vec<BatchTrial>,
    #[serde(skip)]
    pub local: Option<LocalStudy>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BatchTrial {
    pub seed: u64,
    #[serde(deserialize_with = "bounded::<_, _, 2>")]
    pub variants: Vec<TrialSummary>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TrialSummary {
    pub summary: Summary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busiest_fraction: Option<f64>,
    #[serde(deserialize_with = "bounded::<_, _, 64>")]
    pub receivers: Vec<Option<ReceptionStats>>,
}

impl From<&SimulationReport> for TrialSummary {
    fn from(report: &SimulationReport) -> Self {
        Self {
            summary: report.summary.clone(),
            busiest_fraction: report
                .nodes
                .iter()
                .filter_map(|node| node.busy_fraction)
                .max_by(f64::total_cmp),
            receivers: report.nodes.iter().map(|node| node.reception).collect(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RecordedResult {
    pub summary: Summary,
    #[serde(deserialize_with = "bounded::<_, _, 64>")]
    pub nodes: Vec<NodeStats>,
    #[serde(deserialize_with = "bounded::<_, _, 4096>")]
    pub messages: Vec<Recipient>,
    pub missing_paths: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StudyRun {
    pub scenario: [u8; 32],
    pub propagation: Option<[u8; 32]>,
    pub radio: [u8; 32],
    pub settings: String,
    #[serde(deserialize_with = "bounded::<_, _, 64>")]
    pub profiles: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<RecordedResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<[String; 9]>,
    pub truncated: bool,
    pub unknown: bool,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "bounded::<_, _, 4096>"
    )]
    pub packets: Vec<String>,
    #[serde(deserialize_with = "bounded::<_, _, 8192>")]
    pub events: Vec<Event>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collision_receiver: Option<u64>,
    #[serde(skip)]
    pub index: Vec<Vec<usize>>,
    #[serde(skip)]
    pub delivery_paths: Vec<Vec<u64>>,
}

pub(super) struct Replay {
    pub variant: usize,
    pub message: usize,
    pub events: Vec<Event>,
    pub index: Vec<usize>,
    pub truncated: bool,
    pub delivery_path: Vec<u64>,
}

impl Replay {
    pub fn capture(variant: usize, message: usize, report: SimulationReport) -> Self {
        let redacted = report.redacted();
        let messages = redacted.recipients.get(message).into_iter();
        let delivery_path = delivery_paths(&redacted.trace, messages)
            .pop()
            .unwrap_or_default();
        let mut events = redacted
            .trace
            .into_iter()
            .map(Event::from)
            .collect::<Vec<_>>();
        events.sort_by_key(|event| event.at);
        let index = events
            .iter()
            .enumerate()
            .filter_map(|(i, event)| (event.message == message as u64 + 1).then_some(i))
            .collect();
        Self {
            variant,
            message,
            events,
            index,
            truncated: report.trace_truncated,
            delivery_path,
        }
    }
}

impl StudyRun {
    pub fn message_count(&self) -> usize {
        self.result
            .as_ref()
            .map_or(self.packets.len(), |result| result.messages.len())
    }
}

impl Study {
    pub fn capture(
        cases: Vec<Arc<PreparedCase>>,
        seed: u64,
        trace_rows: u32,
        reports: Vec<SimulationReport>,
        cancel: &CancellationToken,
    ) -> Result<Self, String> {
        let mut runs = Vec::with_capacity(reports.len());
        let check = || cancel.check().map_err(|_| "Canceled".to_owned());
        for (case, report) in cases.iter().zip(reports) {
            check()?;
            let mut redacted = report.redacted();
            let mut profiles = Vec::new();
            let mut channels = std::collections::BTreeMap::new();
            for (radio, node) in case.project.radios.iter().zip(&redacted.nodes) {
                check()?;
                let next = channels.len() + 1;
                let channel = channels.entry(radio.channel).or_insert(next);
                let firmware = radio.firmware;
                let busy = node
                    .busy_fraction
                    .map_or("unknown".into(), |busy| format!("{:.1}%", busy * 100.));
                let airtime = node.airtime_us.map_or("unknown".into(), |us| {
                    format!("{:.2} ms", us as f64 / 1000.)
                });
                profiles.push(format!(
                    "R{} · {} · Channel C{channel} · {:.2} dBm · busy {busy} · transmit {airtime}\n{firmware:?} @ {}\nflood {:02x?}\ndirect {:02x?}",
                    node.id, super::simulation::role_name(radio.role), radio.power, firmware.revision(), firmware.digest(), firmware.direct_digest(),
                ));
            }
            let delivery_paths = delivery_paths(&redacted.trace, &redacted.recipients);
            redacted.trace.sort_by_key(|row| row.at_us);
            let mut events = Vec::with_capacity(redacted.trace.len());
            for row in redacted.trace {
                check()?;
                events.push(Event::from(row));
            }
            let input = &case.project.draft;
            let kind = match input.effective_retry(&case.project.radios) {
                Some(policy) => format!("Direct · MeshCore retry {policy:?}"),
                None if input.direct => "Direct with confirmation".into(),
                None => "Group message".into(),
            };
            let extra_group = input.group_stream.map_or_else(String::new, |group| {
                format!(" · additional group stream at +{} ms", group.offset_ms)
            });
            let route = input
                .direct_path
                .as_ref()
                .filter(|_| input.direct)
                .map_or_else(String::new, |path| {
                    format!(" · explicit route with {} relay hops", path.len())
                });
            let propagation = case.medium.settings().map_or_else(
                || "Terrain path evidence".to_owned(),
                |settings| {
                    format!(
                        "Terrain paths · {} · land cover {}",
                        settings.propagation.model.coverage_model().label(),
                        if settings.land_cover.enabled {
                            "on"
                        } else {
                            "off"
                        }
                    )
                },
            );
            runs.push(StudyRun {
                scenario: report.scenario_digest,
                propagation: report.propagation_digest,
                radio: RADIO.digest(),
                settings: format!(
                    "{propagation} · Ruleset {} · {kind}{route}{extra_group} · {} bytes × {} per sender every {} ms · sender jitter 0–{} ms · deadline +{} ms · observe {} ms + {} ms drain · SF7 / 125 kHz / 4/5 · {:?}",
                    report.ruleset, input.payload, input.count, input.interval_ms, input.jitter_ms, input.deadline_ms, input.end_ms, input.drain_ms,
                    ridgecast_engine::simulation::scenario::Limits { trace_rows, ..input.limits },
                ),
                profiles,
                result: Some(RecordedResult {
                    summary: redacted.summary,
                    nodes: redacted.nodes,
                    messages: redacted.recipients,
                    missing_paths: case.missing_paths,
                }),
                metrics: None,
                truncated: report.trace_truncated,
                unknown: report.has_unknown,
                packets: vec![],
                events,
                collision_receiver: None,
                index: vec![],
                delivery_paths,
            });
        }
        Ok(Self {
            schema: 2,
            seed,
            runs,
            trials: vec![],
            local: Some(LocalStudy { cases, trace_rows }),
        }
        .indexed())
    }

    pub fn read(reader: impl std::io::Read, cancel: &CancellationToken) -> Result<Self, String> {
        use std::io::Read;
        const CAP: u64 = 16 * 1024 * 1024;
        let mut bytes = Vec::new();
        let mut reader = reader.take(CAP + 1);
        let mut buffer = [0; 16384];
        loop {
            cancel.check().map_err(|_| "Open canceled.")?;
            let n = reader.read(&mut buffer).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..n]);
        }
        cancel.check().map_err(|_| "Open canceled.")?;
        if bytes.len() as u64 > CAP {
            return Err("Historical study exceeds 16 MiB.".into());
        }
        let study: Self =
            serde_json::from_slice(&bytes).map_err(|e| format!("Invalid historical study: {e}"))?;
        if !matches!(study.schema, 1 | 2)
            || study.runs.is_empty()
            || study.runs.iter().any(|run| !valid_run(study.schema, run))
            || study.trials.iter().any(|trial| {
                trial.variants.len() != study.runs.len()
                    || trial
                        .variants
                        .iter()
                        .zip(&study.runs)
                        .any(|(variant, run)| {
                            !valid_summary(&variant.summary, run.message_count())
                                || variant
                                    .busiest_fraction
                                    .is_some_and(|fraction| !(0.0..=1.0).contains(&fraction))
                                || variant.receivers.len() != run.profiles.len()
                                || variant
                                    .receivers
                                    .iter()
                                    .any(|&stats| !valid_reception(stats))
                        })
            })
        {
            return Err("Unsupported or invalid historical study.".into());
        }
        cancel.check().map_err(|_| "Open canceled.")?;
        Ok(study.indexed())
    }

    fn indexed(mut self) -> Self {
        for run in &mut self.runs {
            run.index = vec![vec![]; run.message_count()];
            for (i, event) in run.events.iter().enumerate() {
                run.index[event.message as usize - 1].push(i);
            }
        }
        self
    }
}

fn valid_run(schema: u16, run: &StudyRun) -> bool {
    let radios = run.profiles.len();
    let count = run.message_count();
    let ids = 1..=radios as u64;
    if !(2..=64).contains(&radios)
        || count == 0
        || run.settings.len() > 1024
        || run.profiles.iter().any(|profile| profile.len() > 1024)
        || !run.events.is_sorted_by_key(|event| event.at)
        || run.collision_receiver.is_some_and(|receiver| {
            !ids.contains(&receiver)
                || run
                    .events
                    .iter()
                    .any(|event| event.actor != receiver || event.collision.is_none())
        })
        || run.events.iter().any(|event| !event.valid(radios, count))
    {
        return false;
    }
    match (schema, &run.result, &run.metrics) {
        (1, None, Some(metrics)) => {
            metrics.iter().all(|metric| metric.len() <= 128)
                && run.packets.iter().all(|packet| packet.len() <= 256)
        }
        (2, Some(result), None) => {
            run.packets.is_empty()
                && valid_summary(&result.summary, count)
                && result.nodes.len() == radios
                && result.nodes.iter().enumerate().all(|(i, node)| {
                    node.id == i as u64 + 1
                        && valid_reception(node.reception)
                        && node
                            .busy_fraction
                            .is_none_or(|value| (0.0..=1.0).contains(&value))
                })
                && result.missing_paths <= radios * (radios - 1)
                && result.messages.iter().enumerate().all(|(i, m)| {
                    m.message == i as u64 + 1
                        && m.source != m.recipient
                        && ids.contains(&m.source)
                        && ids.contains(&m.recipient)
                        && m.created_us <= m.deadline_us
                        && m.deadline_us <= 1_200_000_000
                        && m.delivered_us
                            .is_none_or(|t| m.created_us <= t && t <= 600_000_000)
                        && m.confirmed_us
                            .is_none_or(|t| m.created_us <= t && t <= 600_000_000)
                })
        }
        _ => false,
    }
}

fn valid_summary(summary: &Summary, count: usize) -> bool {
    let opportunities = count as u64;
    let counts = [
        summary.timely,
        summary.late,
        summary.missed,
        summary.unknown,
        summary.censored,
    ]
    .map(u64::from);
    valid_reception(summary.reception)
        && u64::from(summary.opportunities) == opportunities
        && counts.iter().sum::<u64>() == opportunities
        && counts[..3].iter().sum::<u64>() == u64::from(summary.eligible)
        && counts[..2].iter().sum::<u64>() == u64::from(summary.delivered)
        && summary.latency.arrivals == summary.delivered
        && summary.required <= summary.opportunities
        && summary.confirmation_eligible <= summary.required
        && u64::from(summary.confirmed) + u64::from(summary.confirmed_late)
            <= u64::from(summary.confirmation_eligible)
}

fn valid_reception(stats: Option<ReceptionStats>) -> bool {
    stats.is_none_or(|s| {
        [
            s.decoded,
            s.collisions,
            s.receiver_busy,
            s.interrupted,
            s.other_losses,
            s.weak,
            s.deaf,
            s.incompatible,
            s.censored,
        ]
        .into_iter()
        .all(|count| count <= 64_000_000)
    })
}
