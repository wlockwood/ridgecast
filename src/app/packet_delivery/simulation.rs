//! Draft traffic belongs to the study. Physical radios and RF settings come
//! from the open project and are frozen independently for each completed case.
pub(super) mod live;
pub(super) mod trace;

use super::reports::{BatchTrial, Study};
use crate::{
    analysis::{
        alternative::{AlternativeV1, preview_cancellable},
        jobs::CancellationToken,
    },
    engine::{
        landcover::{LandCoverConfig, LandCoverManager},
        propagation::PropagationSettings,
        terrain::TerrainManager,
    },
    graph::{
        models::{NodeId, NodeProfile, NodeType, ResolvedNodeProfile, SystemProfile},
        routing::MeshNetwork,
    },
    link_solve::LinkSolve,
};
use ridgecast_engine::simulation::{
    Medium, PreparedScenario, RunStatus, ScenarioV1, SimError, prepare, prepare_run_medium,
    profiles::{Firmware, PacketClass, RADIO, Rebroadcast, Role},
    random::{DrawKey, Draws, Purpose},
    report::{SimulationReport, run_with_snapshot},
    scenario::{
        CompanionRetry, DirectSettings, Endpoint, Limits, Message, Observation, RadioSettings,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
};

pub(super) const MAX_RADIOS: usize = 64;
pub(super) const MAX_ENTRIES: usize = 4096;
pub(super) const MAX_TRIALS: u8 = 8;

pub(super) fn participant(node: &NodeProfile) -> bool {
    node.enabled && node.node_type != NodeType::Marker
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Override {
    pub role: Option<Role>,
    pub channel: u64,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct GroupStream {
    pub sender: Option<NodeId>,
    pub recipient: Option<NodeId>,
    pub offset_ms: u64,
}

#[derive(Clone, PartialEq)]
pub(super) struct SimulationDraft {
    pub firmware: Option<Firmware>,
    pub firmware_overrides: BTreeMap<NodeId, Firmware>,
    pub accept_modem: bool,
    pub overrides: BTreeMap<NodeId, Override>,
    pub senders: BTreeSet<NodeId>,
    pub target: Option<NodeId>,
    pub direct: bool,
    pub direct_path: Option<Vec<NodeId>>,
    pub group_stream: Option<GroupStream>,
    pub jitter_ms: u64,
    pub retry: CompanionRetry,
    pub payload: u16,
    pub interval_ms: u64,
    pub count: u16,
    pub deadline_ms: u64,
    pub end_ms: u64,
    pub drain_ms: u64,
    pub limits: Limits,
    pub seed: u64,
    pub trials: u8,
    pub alternative: Option<u32>,
}

impl Default for SimulationDraft {
    fn default() -> Self {
        Self {
            firmware: None,
            firmware_overrides: BTreeMap::new(),
            accept_modem: false,
            overrides: BTreeMap::new(),
            senders: BTreeSet::new(),
            target: None,
            direct: false,
            direct_path: None,
            group_stream: None,
            jitter_ms: 0,
            retry: CompanionRetry::Repeat,
            payload: 8,
            interval_ms: 100,
            count: 1,
            deadline_ms: 1000,
            end_ms: 2000,
            drain_ms: 0,
            limits: Limits {
                trace_rows: 8192,
                ..Default::default()
            },
            seed: 0,
            trials: 4,
            alternative: None,
        }
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct Radio {
    pub id: NodeId,
    pub firmware: Firmware,
    pub role: Role,
    pub channel: u64,
    pub power: f64,
}

/// The study roles for project users and repeaters, respectively.
pub(super) fn roles_for_firmware(firmware: Firmware) -> [Role; 2] {
    match firmware {
        Firmware::MeshCore118 => [Role::Companion, Role::SimpleRepeater],
        Firmware::Meshtastic2716 => [Role::Client, Role::Router],
    }
}

pub(super) fn role_name(role: Role) -> &'static str {
    match role {
        Role::Companion => "MeshCore Companion",
        Role::SimpleRepeater => "MeshCore Simple repeater",
        Role::Client => "Meshtastic Client",
        Role::Router => "Meshtastic Router",
    }
}

pub(super) fn firmware_name(firmware: Firmware) -> &'static str {
    match firmware {
        Firmware::MeshCore118 => "MeshCore 1.18",
        Firmware::Meshtastic2716 => "Meshtastic 2.7.16",
    }
}

impl SimulationDraft {
    pub fn set_firmware(&mut self, firmware: Firmware) {
        self.firmware = Some(firmware);
        let roles = roles_for_firmware(firmware);
        self.overrides.retain(|id, entry| {
            if !self.firmware_overrides.contains_key(id) {
                entry.role = entry.role.filter(|role| roles.contains(role));
            }
            entry.role.is_some() || entry.channel > 1
        });
    }

    pub fn firmware_for(&self, id: NodeId) -> Option<Firmware> {
        self.firmware_overrides.get(&id).copied().or(self.firmware)
    }

    pub fn traffic_endpoints(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.senders.iter().copied().chain(self.target).chain(
            self.group_stream
                .into_iter()
                .flat_map(|group| [group.sender, group.recipient].into_iter().flatten()),
        )
    }

    pub fn role(&self, node: &NodeProfile) -> Option<Role> {
        let roles = roles_for_firmware(self.firmware_for(node.id)?);
        let [user, repeater] = roles;
        let role = self
            .overrides
            .get(&node.id)
            .and_then(|entry| entry.role)
            .filter(|role| roles.contains(role));
        Some(role.unwrap_or(if node.node_type == NodeType::Repeater {
            repeater
        } else {
            user
        }))
    }

    pub fn effective_retry(&self, radios: &[Radio]) -> Option<CompanionRetry> {
        (self.direct
            && radios
                .iter()
                .any(|r| self.senders.contains(&r.id) && r.firmware == Firmware::MeshCore118))
        .then_some(self.retry)
    }

    pub fn set_endpoint(&mut self, sender: bool, id: NodeId) {
        if sender {
            self.senders.clear();
            self.senders.insert(id);
        } else {
            self.target = Some(id);
        }
    }

    pub fn timing_issues(&self) -> Vec<String> {
        let mut issues = Vec::new();
        let streams = self.senders.len() + usize::from(self.group_stream.is_some());
        if self.senders.is_empty() || streams * usize::from(self.count) > 4096 {
            issues.push("Choose senders and schedule 1–4,096 messages.".into());
        }
        if self.target.is_none() {
            issues.push("Choose a recipient.".into());
        }
        if self.target.is_some_and(|id| self.senders.contains(&id)) {
            issues.push("Choose different sending and receiving radios.".into());
        }
        if let Some(stream) = self.group_stream
            && (stream.sender.is_none()
                || stream.recipient.is_none()
                || stream.sender == stream.recipient)
        {
            issues
                .push("Choose different sender and recipient radios for the group stream.".into());
        }
        let offset = self.group_stream.map_or(0, |stream| stream.offset_ms);
        if u64::from(self.count.saturating_sub(1)) * self.interval_ms + offset + self.jitter_ms
            >= self.end_ms
        {
            issues.push("The last message must start before observation ends.".into());
        }
        if self.end_ms + self.drain_ms > 600_000 {
            issues.push("Observation and drain together cannot exceed 600 seconds.".into());
        }
        issues
    }

    pub fn network_issues(&self, mesh: &MeshNetwork, nodes: &[&NodeProfile]) -> Vec<String> {
        let mut issues = Vec::new();
        if !(2..=MAX_RADIOS).contains(&nodes.len()) {
            issues.push(format!(
                "This study needs 2–{MAX_RADIOS} enabled radios. The network has {}{}.",
                nodes.len().min(MAX_RADIOS + 1),
                if nodes.len() > MAX_RADIOS {
                    " or more"
                } else {
                    ""
                }
            ));
            return issues;
        }
        if self.firmware.is_none() {
            issues.push("Choose a firmware model to review the role mapping.".into());
        }
        if self
            .target
            .is_some_and(|id| !nodes.iter().any(|node| node.id == id))
        {
            issues.push("The recipient is unavailable. Choose an enabled radio.".into());
        }
        for &id in &self.senders {
            if !nodes.iter().any(|node| node.id == id) {
                issues.push(format!(
                    "Sender #{id} is unavailable. Choose an enabled radio."
                ));
            }
            if let Some(target) = self.target
                && self.firmware_for(id) != self.firmware_for(target)
            {
                issues.push(format!(
                    "Sender #{id} and the recipient need compatible firmware."
                ));
            }
        }
        if let Some(stream) = self.group_stream {
            for id in [stream.sender, stream.recipient].into_iter().flatten() {
                if !nodes.iter().any(|node| node.id == id) {
                    issues.push(format!("Group stream radio #{id} is unavailable."));
                }
            }
            if let (Some(sender), Some(recipient)) = (stream.sender, stream.recipient)
                && self.firmware_for(sender) != self.firmware_for(recipient)
            {
                issues.push("The group sender and recipient need compatible firmware.".into());
            }
        }
        if self.direct
            && let Some(path) = &self.direct_path
        {
            if self
                .senders
                .iter()
                .any(|&id| self.firmware_for(id) != Some(Firmware::MeshCore118))
            {
                issues
                    .push("Explicit relay paths are available for MeshCore direct traffic.".into());
            }
            for &id in path {
                if !nodes.iter().any(|node| node.id == id)
                    || self.senders.contains(&id)
                    || self.target == Some(id)
                {
                    issues.push(format!(
                        "Route hop #{id} must be an enabled intermediate radio."
                    ));
                }
            }
        }
        for node in nodes {
            if node.radio.follow_peer
                || !(20_000_000..=u64::from(u32::MAX)).contains(&node.radio.hz(mesh.frequency_mhz))
            {
                issues.push(format!(
                    "{} needs a fixed carrier supported by this model (20–4,294 MHz).",
                    node.name
                ));
            }
        }
        if !self.accept_modem && !modem_differences(mesh, nodes).is_empty() {
            issues.push(
                "Review the requested and available modem settings under Radio assumptions.".into(),
            );
        }
        issues
    }

    pub fn comparison_differences(&self, base: &FrozenCase, radios: &[Radio]) -> Vec<&'static str> {
        let before = &base.draft;
        let senders = |draft: &Self, radios: &[Radio]| {
            radios
                .iter()
                .filter(|r| draft.senders.contains(&r.id))
                .map(|r| r.id)
                .collect::<Vec<_>>()
        };
        [
            (
                self.senders != before.senders
                    || senders(self, radios) != senders(before, &base.radios),
                "senders",
            ),
            (
                before
                    .traffic_endpoints()
                    .any(|id| self.firmware_for(id) != before.firmware_for(id)),
                "firmware model",
            ),
            (self.target != before.target, "recipient"),
            (self.count != before.count, "message count"),
            (self.payload != before.payload, "payload size"),
            (
                self.count > 1 && self.interval_ms != before.interval_ms,
                "spacing",
            ),
            (self.deadline_ms != before.deadline_ms, "deadline"),
            (self.direct != before.direct, "reply mode"),
            (
                self.direct && self.direct_path != before.direct_path,
                "direct path",
            ),
            (self.group_stream != before.group_stream, "group stream"),
            (self.jitter_ms != before.jitter_ms, "sender start jitter"),
            (
                self.firmware == before.firmware
                    && self.effective_retry(radios) != before.effective_retry(&base.radios),
                "retry policy",
            ),
            (
                (self.end_ms, self.drain_ms) != (before.end_ms, before.drain_ms),
                "observation and drain",
            ),
        ]
        .into_iter()
        .filter_map(|(changed, field)| changed.then_some(field))
        .collect()
    }

    pub fn radios(&self, mesh: &MeshNetwork, nodes: &[&NodeProfile]) -> Vec<Radio> {
        let mut radios = nodes
            .iter()
            .filter_map(|node| {
                let role = self.role(node)?;
                Some(Radio {
                    id: node.id,
                    firmware: self.firmware_for(node.id)?,
                    role,
                    channel: self
                        .overrides
                        .get(&node.id)
                        .map_or(1, |entry| entry.channel.max(1)),
                    power: mesh.resolve_node(node.id)?.tx_power_dbm,
                })
            })
            .collect::<Vec<_>>();
        radios.sort_by_key(|r| r.id);
        radios
    }
}

pub(super) fn modem_differences(
    mesh: &MeshNetwork,
    nodes: &[&NodeProfile],
) -> Vec<(String, String)> {
    let mut differences = BTreeMap::new();
    for node in nodes {
        let Some(system) = node.system_id.as_ref().and_then(|id| mesh.get_system(id)) else {
            continue;
        };
        if let Some(requested) = modem_difference(system) {
            differences
                .entry(system.id.as_str())
                .or_insert((system.name.clone(), requested));
        }
    }
    differences.into_values().collect()
}

pub(super) fn modem_difference(system: &SystemProfile) -> Option<String> {
    let phy = system.lora?;
    (phy.spreading_factor != RADIO.spreading_factor
        || phy.bandwidth_hz != RADIO.bandwidth_hz
        || phy.coding_denominator != RADIO.coding_rate_denominator
        || phy.preamble_symbols != u16::from(RADIO.preamble_symbols))
    .then(|| {
        format!(
            "SF{}, {} kHz, 4/{}, {}-symbol preamble",
            phy.spreading_factor,
            f64::from(phy.bandwidth_hz) / 1000.,
            phy.coding_denominator,
            phy.preamble_symbols
        )
    })
}

#[derive(Clone)]
pub(super) struct RadioEnvironment {
    pub terrain: Arc<TerrainManager>,
    pub land_cover: Arc<LandCoverManager>,
    pub population: Arc<crate::engine::population::PopulationManager>,
    pub cover: LandCoverConfig,
    pub propagation: PropagationSettings,
}

pub(super) struct ProjectRun {
    pub mesh: MeshNetwork,
    pub draft: SimulationDraft,
    pub environment: RadioEnvironment,
    pub baseline: Option<Arc<PreparedCase>>,
    pub name: String,
}

pub(super) struct FrozenCase {
    pub draft: SimulationDraft,
    pub radios: Vec<Radio>,
    pub nodes: Vec<ResolvedNodeProfile>,
    pub frequency_mhz: f64,
    pub name: String,
    topology_revision: u64,
}

impl FrozenCase {
    pub(super) fn capture(
        mesh: &MeshNetwork,
        draft: SimulationDraft,
        name: String,
    ) -> Result<Self, String> {
        if mesh.node_count() > MAX_ENTRIES {
            return Err(format!(
                "Traffic Simulation supports projects with up to {MAX_ENTRIES} entries."
            ));
        }
        let participants = mesh
            .nodes()
            .filter(|node| participant(node))
            .take(MAX_RADIOS + 1)
            .collect::<Vec<_>>();
        let mut issues = draft.timing_issues();
        issues.extend(draft.network_issues(mesh, &participants));
        if !issues.is_empty() {
            return Err(issues.join("\n"));
        }
        let radios = draft.radios(mesh, &participants);
        let nodes = radios
            .iter()
            .map(|radio| {
                mesh.resolve_node(radio.id)
                    .ok_or("An enabled radio was removed.")
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            draft,
            radios,
            nodes,
            frequency_mhz: mesh.frequency_mhz,
            name,
            topology_revision: mesh.topology_revision(),
        })
    }

    pub fn matches_project(&self, mesh: &MeshNetwork) -> bool {
        if self.draft.alternative.is_some()
            || self.frequency_mhz != mesh.frequency_mhz
            || mesh.node_count() > MAX_ENTRIES
        {
            return false;
        }
        self.topology_revision == mesh.topology_revision()
            || (mesh
                .nodes()
                .filter(|node| participant(node))
                .take(MAX_RADIOS + 1)
                .count()
                == self.nodes.len()
                && self.nodes.iter().all(|node| {
                    mesh.get_node(node.id).is_some_and(participant)
                        && mesh.resolve_node(node.id).as_ref() == Some(node)
                }))
    }

    pub fn scenario(
        &self,
        seed: u64,
        trace_rows: u32,
        cancel: &CancellationToken,
    ) -> Result<PreparedScenario, SimError> {
        let draft = &self.draft;
        let mut endpoints = Vec::with_capacity(self.radios.len());
        let mut traffic = Vec::new();
        let target = draft
            .target
            .ok_or(SimError::InvalidInput("Choose a recipient"))?;
        let path = draft
            .direct_path
            .as_ref()
            .map(|nodes| nodes.iter().map(|id| *id as u8).collect::<Vec<_>>());
        let offset = |sender, stream| {
            if draft.jitter_ms == 0 {
                return 0;
            }
            Draws::new(seed, 0).draw(DrawKey {
                actor: u64::from(sender),
                packet: 0,
                attempt: 0,
                purpose: Purpose::Traffic,
                index: stream,
            }) % (draft.jitter_ms + 1)
        };
        for tx in &self.radios {
            cancel.check().map_err(|_| SimError::Canceled)?;
            endpoints.push(Endpoint {
                id: tx.id.into(),
                firmware: tx.firmware,
                firmware_digest: tx.firmware.digest(),
                role: tx.role,
                rebroadcast: (tx.firmware == Firmware::Meshtastic2716).then_some(Rebroadcast::All),
                radio: Some(RadioSettings {
                    profile_digest: RADIO.digest(),
                    channel: tx.channel,
                    tx_power_dbm: Some(tx.power),
                }),
                initial_seen: vec![],
            });
            if !draft.senders.contains(&tx.id) {
                continue;
            }
            let start_ms = offset(tx.id, 0);
            for i in 0..draft.count {
                cancel.check().map_err(|_| SimError::Canceled)?;
                let at_us = (start_ms + u64::from(i) * draft.interval_ms) * 1000;
                traffic.push(Message {
                    id: traffic.len() as u64 + 1,
                    source: tx.id.into(),
                    recipients: vec![target.into()],
                    background: false,
                    packet: if draft.direct {
                        PacketClass::Direct
                    } else {
                        tx.firmware.packet()
                    },
                    direct: draft.direct.then_some(match tx.firmware {
                        Firmware::MeshCore118 => DirectSettings::MeshCore {
                            path: path.clone(),
                            retry: draft.retry,
                        },
                        Firmware::Meshtastic2716 => DirectSettings::Meshtastic { next_hop: None },
                    }),
                    payload_bytes: draft.payload,
                    at_us,
                    deadline_us: at_us + draft.deadline_ms * 1000,
                });
            }
        }
        if let Some(group) = draft.group_stream {
            let tx = self
                .radios
                .iter()
                .find(|radio| Some(radio.id) == group.sender)
                .ok_or(SimError::InvalidInput("Choose an enabled group sender"))?;
            let recipient = group
                .recipient
                .ok_or(SimError::InvalidInput("Choose a group recipient"))?;
            let start_ms = group.offset_ms + offset(tx.id, 1);
            for i in 0..draft.count {
                cancel.check().map_err(|_| SimError::Canceled)?;
                let at_us = (start_ms + u64::from(i) * draft.interval_ms) * 1000;
                traffic.push(Message {
                    id: traffic.len() as u64 + 1,
                    source: tx.id.into(),
                    recipients: vec![recipient.into()],
                    background: false,
                    packet: tx.firmware.packet(),
                    direct: None,
                    payload_bytes: draft.payload,
                    at_us,
                    deadline_us: at_us + draft.deadline_ms * 1000,
                });
            }
        }
        prepare(ScenarioV1 {
            schema: 1,
            ruleset: 2,
            seed,
            endpoints,
            traffic,
            limits: Limits {
                trace_rows,
                ..draft.limits
            },
            observation: Observation {
                start_us: 0,
                end_us: draft.end_ms * 1000,
                drain_us: draft.drain_ms * 1000,
            },
        })
    }
}

pub(super) struct PreparedCase {
    pub project: FrozenCase,
    pub medium: Arc<Medium>,
    pub missing_paths: usize,
}

impl PreparedCase {
    pub fn inspect(
        &self,
        seed: u64,
        receiver: u64,
        cancel: &CancellationToken,
    ) -> Result<SimulationReport, String> {
        let radio = self
            .radios_for_alias(receiver)
            .ok_or("Unknown collision receiver.")?;
        let scenario = self
            .project
            .scenario(seed, 8192, cancel)
            .map_err(|error| error.to_string())?;
        let snapshot = scenario.radios().with_prepared_medium(&self.medium);
        completed_report(
            ridgecast_engine::simulation::report::inspect_collisions(
                &scenario, snapshot, radio, cancel,
            )
            .map_err(|error| error.to_string())?,
        )
    }

    fn radios_for_alias(&self, alias: u64) -> Option<u64> {
        self.project
            .radios
            .get(alias.checked_sub(1)? as usize)
            .map(|radio| u64::from(radio.id))
    }

    pub fn run(
        &self,
        seed: u64,
        trace_rows: u32,
        message: Option<u64>,
        cancel: &CancellationToken,
    ) -> Result<SimulationReport, String> {
        let errors = |error: SimError| error.to_string();
        let scenario = self
            .project
            .scenario(seed, trace_rows, cancel)
            .map_err(errors)?;
        let snapshot = scenario.radios().with_prepared_medium(&self.medium);
        let report = run_with_snapshot(&scenario, snapshot, message, cancel).map_err(errors)?;
        completed_report(report)
    }

    pub fn watch(
        &self,
        seed: u64,
        trace_rows: u32,
        cancel: &CancellationToken,
        publish: &mut dyn FnMut(
            ridgecast_engine::simulation::trace::LiveBatch,
        ) -> Result<(), SimError>,
    ) -> Result<SimulationReport, String> {
        let scenario = self
            .project
            .scenario(seed, trace_rows, cancel)
            .map_err(|e| e.to_string())?;
        let snapshot = scenario.radios().with_prepared_medium(&self.medium);
        let report = ridgecast_engine::simulation::report::watch_with_snapshot(
            &scenario, snapshot, cancel, publish,
        )
        .map_err(|e| e.to_string())?;
        completed_report(report)
    }
}

fn completed_report(report: SimulationReport) -> Result<SimulationReport, String> {
    if report.status != RunStatus::Reached {
        return Err(format!(
            "Simulation incomplete at {} µs ({:?}).",
            report.observed_until_us, report.status
        ));
    }
    Ok(report)
}

impl ProjectRun {
    pub fn run_trials_with_progress(
        self,
        cancel: &CancellationToken,
        progress: &mut impl FnMut(u8),
    ) -> Result<Study, String> {
        let seed = self.draft.seed;
        let trace_rows = self.draft.limits.trace_rows;
        let count = self.draft.trials;
        evaluate_trials(
            self.prepare(cancel)?,
            seed,
            trace_rows,
            count,
            cancel,
            progress,
        )
    }

    pub fn prepare(self, cancel: &CancellationToken) -> Result<Vec<Arc<PreparedCase>>, String> {
        let alternative = if let Some(id) = self.draft.alternative {
            let option: &AlternativeV1 = self.mesh.config.alternatives.iter().find(|option| option.id == id)
                .ok_or("The saved alternative was removed. Choose the open network or another alternative.")?;
            let preview = preview_cancellable(&self.mesh, option, &|| cancel.is_canceled())
                .map_err(|conflicts| {
                    conflicts
                        .into_iter()
                        .map(|conflict| conflict.0)
                        .collect::<Vec<_>>()
                        .join("\n")
                })?;
            Some((option.name.clone(), preview.network))
        } else {
            None
        };
        let (name, mesh) = alternative
            .as_ref()
            .map_or((self.name, &self.mesh), |(name, mesh)| (name.clone(), mesh));
        let case = FrozenCase::capture(mesh, self.draft, name)?;
        if let Some(baseline) = &self.baseline {
            let differences = case
                .draft
                .comparison_differences(&baseline.project, &case.radios);
            if !differences.is_empty() {
                return Err(format!(
                    "Match the baseline traffic before comparing: {}.",
                    differences.join(", ")
                ));
            }
        }
        let seed = case.draft.seed;
        let trace_rows = case.draft.limits.trace_rows;
        let scenario = case
            .scenario(seed, trace_rows, cancel)
            .map_err(|error| error.to_string())?;
        let solve = LinkSolve {
            nodes: case.nodes.clone(),
            frequency_mhz: case.frequency_mhz,
            propagation: self.environment.propagation,
            land_cover_config: self.environment.cover,
            terrain: self.environment.terrain,
            land_cover: self.environment.land_cover,
            population: self.environment.population,
            snr_marginal_db: mesh.config.snr_color_marginal,
            ambient_noise: mesh.config.ambient_noise.clone(),
            lidar_storage: Default::default(),
            population_data_revision: 0,
            propagation_status: String::new(),
            cache: None,
            target: None,
            cancel: None,
            saved_links: None,
        };

        // Loading local tiles can advance the revision while preparing paths.
        // Retry a few times, but never mix paths from different revisions.
        for node in &solve.nodes {
            cancel.check().map_err(|_| "Simulation stopped.")?;
            solve.terrain.get_elevation_blocking(node.lat, node.lon);
        }
        let snapshot = scenario.radios().with_link_solve(&solve);
        let medium = (0..4).find_map(|attempt| match prepare_run_medium(&snapshot, cancel, case.draft.limits) {
            Err(SimError::Canceled) if !cancel.is_canceled() && attempt < 3 => None,
            result => Some(result),
        }).expect("the final terrain attempt returns its result").map_err(|error| {
            if error == SimError::Canceled && !cancel.is_canceled() {
                "Terrain or surface data changed while preparing paths. Try the study again once the data settles.".into()
            } else {
                error.to_string()
            }
        })?;
        let missing_paths = medium.missing_path_count();
        let candidate = Arc::new(PreparedCase {
            project: case,
            medium,
            missing_paths,
        });
        let mut cases = self.baseline.into_iter().collect::<Vec<_>>();
        cases.push(candidate);
        Ok(cases)
    }
}

pub(super) fn run_prepared(
    cases: Vec<Arc<PreparedCase>>,
    seed: u64,
    trace_rows: u32,
    cancel: &CancellationToken,
) -> Result<Study, String> {
    let reports = simulate_cases(&cases, seed, trace_rows, cancel)?;
    Study::capture(cases, seed, trace_rows, reports, cancel)
}

pub(super) fn run_prepared_trials(
    cases: Vec<Arc<PreparedCase>>,
    seed: u64,
    trace_rows: u32,
    count: u8,
    cancel: &CancellationToken,
) -> Result<Study, String> {
    evaluate_trials(cases, seed, trace_rows, count, cancel, &mut |_| {})
}

fn evaluate_trials(
    cases: Vec<Arc<PreparedCase>>,
    seed: u64,
    trace_rows: u32,
    count: u8,
    cancel: &CancellationToken,
    progress: &mut impl FnMut(u8),
) -> Result<Study, String> {
    let count = count.clamp(1, MAX_TRIALS);
    let mut trials = Vec::with_capacity(usize::from(count));
    let mut first = Vec::new();
    for i in 0..count {
        progress(i + 1);
        let seed = seed.wrapping_add(u64::from(i));
        let reports = simulate_cases(&cases, seed, 0, cancel)?;
        trials.push(BatchTrial {
            seed,
            variants: reports.iter().map(Into::into).collect(),
        });
        if i == 0 {
            first = reports;
        }
    }
    let mut study = Study::capture(cases, seed, 0, first, cancel)?;
    if let Some(local) = &mut study.local {
        local.trace_rows = trace_rows;
    }
    study.trials = trials;
    Ok(study)
}

fn simulate_cases(
    cases: &[Arc<PreparedCase>],
    seed: u64,
    trace_rows: u32,
    cancel: &CancellationToken,
) -> Result<Vec<SimulationReport>, String> {
    let reports = cases
        .iter()
        .map(|case| case.run(seed, trace_rows, None, cancel))
        .collect::<Result<Vec<_>, _>>()?;
    if reports.len() == 2 && reports[0].traffic_digest != reports[1].traffic_digest {
        return Err("The two studies must use identical traffic and observation windows.".into());
    }
    Ok(reports)
}

pub(super) type Completion = (u64, Result<Study, String>);

pub(super) struct FileJob {
    pub cancel: CancellationToken,
    pub rx: mpsc::Receiver<Result<Option<Study>, String>>,
}

pub(super) struct ReplayJob {
    pub cancel: CancellationToken,
    pub rx: mpsc::Receiver<Result<super::reports::Replay, String>>,
}

pub(super) struct TrialView {
    pub study: Arc<Study>,
    pub variant: usize,
    pub receiver: Option<u64>,
}

#[derive(Default)]
pub(super) struct SimulationState {
    pub active: bool,
    pub draft: SimulationDraft,
    pub baseline: Option<Arc<PreparedCase>>,
    pub results: bool,
    pub generation: u64,
    pub cancel: Option<CancellationToken>,
    pub rx: Option<mpsc::Receiver<Completion>>,
    pub visible: Option<Arc<Study>>,
    pub history: Option<Arc<Study>>,
    pub file: Option<FileJob>,
    pub replay_job: Option<ReplayJob>,
    pub replay: Option<super::reports::Replay>,
    pub live: Option<live::Watch>,
    pub trial_study: Option<TrialView>,
    pub pending_trial_view: Option<TrialView>,
    pub trial_receiver: Option<u64>,
    pub trial_progress: Option<(u8, Arc<AtomicU8>)>,
    pub rf_changed: bool,
    pub status: String,
    pub cursor: trace::Cursor,
    pub message_query: String,
    pub message_filter: Option<ridgecast_engine::simulation::report::Outcome>,
    pub sender_filter: Option<u64>,
}

impl Drop for SimulationState {
    fn drop(&mut self) {
        self.stop();
        let retained = (
            self.visible.take(),
            self.history.take(),
            self.baseline.take(),
            self.replay.take(),
            self.trial_study.take(),
        );
        rayon::spawn(move || drop(retained));
    }
}

impl SimulationState {
    pub fn stop(&mut self) {
        self.live = None;
        self.trial_progress = None;
        self.pending_trial_view = None;
        if let Some(file) = self.file.take() {
            file.cancel.cancel();
            rayon::spawn(move || drop(file));
        }
        self.stop_replay();
        self.generation = self.generation.wrapping_add(1);
        if let Some(token) = self.cancel.take() {
            token.cancel();
            self.status = if self.visible.is_some() {
                "Stopped. Previous study is available in Results."
            } else {
                "Simulation stopped."
            }
            .into();
        }
        if let Some(rx) = self.rx.take() {
            rayon::spawn(move || drop(rx));
        }
    }

    pub fn stop_replay(&mut self) {
        self.cursor.stop_playback();
        if let Some(replay) = self.replay_job.take() {
            replay.cancel.cancel();
            rayon::spawn(move || drop(replay));
        }
        if let Some(replay) = self.replay.take() {
            rayon::spawn(move || drop(replay));
        }
    }

    pub fn reset_replay(&mut self) {
        self.stop_replay();
        self.cursor = Default::default();
        self.message_query.clear();
        self.message_filter = None;
        self.sender_filter = None;
    }

    pub fn begin(&mut self) -> (u64, CancellationToken) {
        self.stop();
        let token = CancellationToken::new();
        self.cancel = Some(token.clone());
        self.status = "Running traffic simulation…".into();
        (self.generation, token)
    }

    pub fn progress_label(&self) -> Option<String> {
        let (total, passed) = self.trial_progress.as_ref()?;
        let trial = passed.load(Ordering::Relaxed);
        Some(if trial == 0 {
            "Preparing terrain paths…".into()
        } else {
            format!("Running trial {trial} of {total}…")
        })
    }

    pub fn back_to_trials(&mut self) {
        let Some(view) = self.trial_study.take() else {
            return;
        };
        let old = self.visible.replace(view.study);
        rayon::spawn(move || drop(old));
        self.reset_replay();
        self.cursor.variant = view.variant;
        self.trial_receiver = view.receiver;
    }

    pub fn finish(&mut self, generation: u64, result: Result<Study, String>) {
        if generation != self.generation {
            rayon::spawn(move || drop(result));
            return;
        }
        self.cancel = None;
        self.rx = None;
        self.trial_progress = None;
        match result {
            Ok(study) => {
                let old_view =
                    std::mem::replace(&mut self.trial_study, self.pending_trial_view.take());
                rayon::spawn(move || drop(old_view));
                self.status.clear();
                self.results = true;
                self.reset_replay();
                self.trial_receiver = None;
                if let Some(run) = study.runs.first() {
                    if run.collision_receiver.is_some() {
                        self.cursor.select_index(run, 0);
                    } else {
                        self.cursor.row = self.cursor.preferred_event(run, None);
                    }
                }
                let old = self.visible.replace(Arc::new(study));
                rayon::spawn(move || drop(old));
            }
            Err(error) => {
                self.pending_trial_view = None;
                self.status = error;
            }
        }
    }
}
