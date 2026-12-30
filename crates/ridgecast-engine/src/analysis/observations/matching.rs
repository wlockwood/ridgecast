//! Station review is independent of project edits and of the legacy Waev solver.
//! Use MeshNetwork::analysis_source_snapshot here. The routing NetworkSnapshot
//! omits coordinates and external identities.
use super::{ObservationSet, SourceFormat};
use crate::analysis::{
    jobs::{AnalysisError, CancellationToken},
    route_input::{RouteOrigin, StudyRoute},
    waev::{WAEV_ID_ATTRIBUTE, waev_id_from_public_key},
};
use crate::engine::{
    landcover::LandCoverConfig, propagation::PropagationSettings, terrain::haversine_distance_m,
};
use crate::graph::{
    models::{NodeId, NodeType},
    routing::MeshNetwork,
};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error as _, MapAccess, Visitor},
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const MAX_STATIONS: usize = 4096;
const MAX_PAIRS: usize = 8_000_000;
const MAX_CANDIDATES: usize = 8;
type Position = (f64, f64);
type Fingerprint = [u8; 32];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchState {
    Confirmed(NodeId),
    Ambiguous,
    Unmatched,
    Excluded,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub id: NodeId,
    pub distance_m: Option<f64>,
    pub evidence: &'static str,
    rank: u8,
}

#[derive(Debug)]
pub struct MatchProposal {
    pub state: MatchState,
    pub reason: &'static str,
    pub candidates: Vec<Candidate>,
    /// None includes multiple distinct event locations. Never borrow project coordinates.
    pub position: Option<Position>,
}

pub struct Review {
    pub stations: BTreeMap<String, MatchProposal>,
    pub auto_matches: BTreeMap<String, NodeId>,
    enabled: BTreeSet<NodeId>,
    source: Fingerprint,
    network: Fingerprint,
}

/// Private, explicit local file. None is a deliberate exclusion.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalStudy {
    #[serde(deserialize_with = "study_version")]
    version: u32,
    source: Fingerprint,
    network: Fingerprint,
    #[serde(deserialize_with = "study_bindings")]
    pub bindings: BTreeMap<String, Option<NodeId>>,
}

fn study_version<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    match u32::deserialize(d)? {
        1 => Ok(1),
        _ => Err(D::Error::custom("Unsupported field study version.")),
    }
}

fn study_bindings<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, Option<NodeId>>, D::Error> {
    struct Bindings;
    impl<'de> Visitor<'de> for Bindings {
        type Value = BTreeMap<String, Option<NodeId>>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("up to 4096 unique station bindings")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut input: M) -> Result<Self::Value, M::Error> {
            let mut bindings = BTreeMap::new();
            while let Some(id) = input.next_key::<String>()? {
                if bindings.len() >= MAX_STATIONS
                    || id.is_empty()
                    || id.len() > super::FIELD_BYTES
                    || bindings.contains_key(&id)
                {
                    return Err(M::Error::custom(
                        "Invalid, duplicate or excessive station binding.",
                    ));
                }
                bindings.insert(id, input.next_value()?);
            }
            Ok(bindings)
        }
    }
    d.deserialize_map(Bindings)
}

fn invalid(reason: &str) -> AnalysisError {
    AnalysisError::InvalidInput(reason.into())
}

impl Review {
    pub fn local_study(&self) -> LocalStudy {
        LocalStudy {
            version: 1,
            source: self.source,
            network: self.network,
            bindings: BTreeMap::new(),
        }
    }

    pub fn validate(&self, saved: &LocalStudy) -> Result<(), AnalysisError> {
        if saved.version != 1 {
            return Err(invalid("Unsupported field study version."));
        }
        if saved.source != self.source || saved.network != self.network {
            return Err(invalid(
                "Stale field study. Recording or network changed. Review the stations again.",
            ));
        }
        if saved
            .bindings
            .keys()
            .any(|s| !self.stations.contains_key(s))
        {
            return Err(invalid("Unknown station in field study."));
        }
        let mut claimed = BTreeSet::new();
        for (station, row) in &self.stations {
            if let MatchState::Confirmed(id) = saved.state(station, row)
                && (!self.enabled.contains(&id) || !claimed.insert(id))
            {
                return Err(invalid(
                    "Choose an enabled radio. Exclude its previous station before reassigning it.",
                ));
            }
        }
        Ok(())
    }
}

impl LocalStudy {
    /// Bound raw JSON strings before serde can grow its unescape buffer.
    /// Six encoded bytes per source byte allow even fully escaped ASCII IDs.
    pub fn decode(bytes: &[u8], cancel: &CancellationToken) -> Result<Self, AnalysisError> {
        if bytes.len() > super::MAX_BYTES {
            return Err(invalid("Study exceeds 8 MiB."));
        }
        let mut quoted = false;
        let mut escaped = false;
        let mut length = 0;
        for chunk in bytes.chunks(super::CHUNK) {
            cancel.check()?;
            for &b in chunk {
                if !escaped && b == b'"' {
                    quoted = !quoted;
                    length = 0;
                } else if quoted {
                    length += 1;
                    if length > 6 * super::FIELD_BYTES {
                        return Err(invalid("Oversized encoded study field."));
                    }
                }
                escaped = quoted && !escaped && b == b'\\';
            }
        }
        let reader = super::waev::Recording { bytes, cancel };
        let result =
            serde_json::from_reader(std::io::BufReader::with_capacity(super::CHUNK, reader));
        cancel.check()?;
        result.map_err(|_|invalid("Invalid or incompatible field study. Use v1 with up to 4096 unique IDs of at most 256 bytes."))
    }

    pub fn state(&self, station: &str, row: &MatchProposal) -> MatchState {
        match self.bindings.get(station) {
            Some(Some(id)) => MatchState::Confirmed(*id),
            Some(None) => MatchState::Excluded,
            None => row.state,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DigestLayout {
    Current,
    WithShortname,
    WholeProfile,
}

fn network_digest(
    network: &MeshNetwork,
    cancel: &CancellationToken,
    layout: DigestLayout,
) -> Result<Fingerprint, AnalysisError> {
    cancel.check()?;
    let mut hash = Sha256::new();
    hash.update(network.frequency_mhz.to_le_bytes());
    let mut nodes = Vec::with_capacity(network.node_count());
    for node in network.nodes() {
        cancel.check()?;
        nodes.push(node);
    }
    nodes.sort_unstable_by_key(|n| n.id);
    let mut systems = BTreeMap::new();
    for node in nodes {
        cancel.check()?;
        if layout == DigestLayout::WholeProfile {
            serde_json::to_writer(&mut hash, node)
                .map_err(|_| invalid("Cannot fingerprint legacy station settings."))?;
            continue;
        }
        // Borrow authored identity, matching and radio inputs. Omit visibility,
        // range circles, coverage display settings, grouping and derived links.
        let identity = (
            node.id,
            &node.name,
            // Retain the v1 tuple position as null. Map labels only matter
            // when recognizing an old checksum during a one-time upgrade.
            (layout == DigestLayout::WithShortname).then_some(&node.shortname),
            node.lat,
            node.lon,
            node.enabled,
            &node.node_type,
            node.attributes.get("field_id"),
            node.attributes.get(WAEV_ID_ATTRIBUTE),
            node.attributes.get("public_key"),
            node.attributes.get("hardware"),
        );
        let radio = (
            &node.system_id,
            &node.radio,
            &node.repeater,
            node.tx_power_dbm,
            node.rx_sensitivity_dbm,
            node.receiver_noise_figure_db,
            node.noise_equivalent_bandwidth_hz,
            &node.equipment_configuration_id,
            &node.noise_floor_mode,
            &node.measured_noise_floors,
            node.system_loss_db,
        );
        let antenna = (
            node.antenna_gain_dbi,
            node.antenna_height_agl,
            node.antenna_height_reference,
            node.antenna_directional,
            node.antenna_azimuth_deg,
            node.antenna_azimuth_target_id,
            node.antenna_front_to_back_db,
            node.antenna_elevation_deg,
            &node.antenna_vertical_response,
            &node.antenna_pattern,
        );
        serde_json::to_writer(&mut hash, &(identity, radio, antenna))
            .map_err(|_| invalid("Cannot fingerprint station settings."))?;
        if let Some(id) = &node.system_id
            && let Some(system) = network.systems.get(id)
        {
            systems.insert(id, system);
        }
    }
    if layout == DigestLayout::WholeProfile {
        for (id, system) in network.systems.iter() {
            cancel.check()?;
            systems.insert(id, system);
        }
    }
    for entry in systems {
        cancel.check()?;
        serde_json::to_writer(&mut hash, &entry)
            .map_err(|_| invalid("Cannot fingerprint system settings."))?;
    }
    Ok(hash.finalize().into())
}

/// Station identity is independent of packet origin. Only use the emitting
/// radio for a relay hop. A mobile observer has no single station position.
fn positions(
    records: &ObservationSet,
    cancel: &CancellationToken,
) -> Result<BTreeMap<String, Option<Position>>, AnalysisError> {
    let mut stations = BTreeMap::new();
    let mut mobile = BTreeSet::new();
    let mut add = |id: &str, position: Option<Position>| -> Result<(), AnalysisError> {
        cancel.check()?;
        let observed = position.or_else(|| records.station_positions.get(id).copied());
        let prev = stations.entry(id.to_owned()).or_insert(observed);
        if observed.is_some() {
            if prev.is_some() && *prev != observed {
                mobile.insert(id.to_owned());
            }
            *prev = observed;
        }
        if stations.len() > MAX_STATIONS {
            return Err(invalid("Review at most 4096 distinct stations at once."));
        }
        Ok(())
    };
    for rx in &records.receptions {
        if let Some(id) = &rx.sender {
            add(id, None)?;
        }
        add(&rx.receiver, rx.event.position)?;
    }
    for tx in &records.transmissions {
        add(&tx.sender, tx.event.position)?;
        add(&tx.receiver, None)?;
    }
    for w in &records.monitoring_windows {
        add(&w.receiver, w.event.position)?;
    }
    for pair in &records.undirected_pairs {
        for id in &pair.stations {
            add(id, None)?;
        }
    }
    for id in mobile {
        stations.insert(id, None);
    }
    Ok(stations)
}

pub fn propose_matches(
    records: &ObservationSet,
    network: &MeshNetwork,
    cancel: &CancellationToken,
) -> Result<Review, AnalysisError> {
    cancel.check()?;
    let positions = positions(records, cancel)?;
    let waev = records.manifest.format == SourceFormat::WaevV1;
    let mut radios = Vec::new();
    let mut enabled = BTreeSet::new();
    for node in network.nodes() {
        cancel.check()?;
        if positions.len().saturating_mul(radios.len() + 1) > MAX_PAIRS {
            return Err(invalid(
                "Review at most 8 million station and radio pairs per import.",
            ));
        }
        let active = node.enabled && node.node_type != NodeType::Marker;
        if active {
            enabled.insert(node.id);
        }
        let attr = node
            .attributes
            .get(if waev { WAEV_ID_ATTRIBUTE } else { "field_id" });
        let id = attr.map(|s| {
            if waev {
                s.trim().to_ascii_uppercase()
            } else {
                s.clone()
            }
        });
        let key = if waev {
            node.attributes
                .get("public_key")
                .and_then(|s| waev_id_from_public_key(s))
        } else {
            None
        };
        radios.push((node, active, id, key, node.active_name()));
    }
    let mut review = Review {
        stations: BTreeMap::new(),
        auto_matches: BTreeMap::new(),
        enabled,
        source: records.manifest.sha256,
        network: network_digest(network, cancel, DigestLayout::Current)?,
    };
    for (station, position) in positions {
        cancel.check()?;
        let mut candidates = Vec::new();
        let mut exact = Vec::new();
        for (node, active, id, key, name) in &radios {
            cancel.check()?;
            let hit = id.as_ref() == Some(&station) || key.as_ref() == Some(&station);
            let conflict = id.as_ref().is_some_and(|i| i != &station)
                || key.as_ref().is_some_and(|k| k != &station);
            if hit {
                exact.push((node.id, *active, conflict));
            }
            let distance_m = position
                .map(|(lat, lon)| haversine_distance_m(lat, lon, node.lat, node.lon))
                .filter(|m| m.is_finite());
            let named =
                station.eq_ignore_ascii_case(name) || station.eq_ignore_ascii_case(&node.name);
            if !hit && (!active || !(named || distance_m.is_some_and(|m| m <= 500.))) {
                continue;
            }
            let evidence = if !active {
                "disabled or marker"
            } else if conflict {
                "conflicting external ID"
            } else if hit {
                "external ID"
            } else if named {
                "similar name"
            } else {
                "nearby"
            };
            let rank = if hit {
                0
            } else if named {
                1
            } else {
                2
            };
            candidates.push(Candidate {
                id: node.id,
                distance_m,
                evidence,
                rank,
            });
            candidates.sort_by(|a, b| {
                a.rank
                    .cmp(&b.rank)
                    .then_with(|| {
                        a.distance_m
                            .unwrap_or(f64::INFINITY)
                            .total_cmp(&b.distance_m.unwrap_or(f64::INFINITY))
                    })
                    .then(a.id.cmp(&b.id))
            });
            candidates.truncate(MAX_CANDIDATES);
        }
        let (state, reason) = match exact.as_slice() {
            [(id, true, false)] => {
                review.auto_matches.insert(station.clone(), *id);
                (MatchState::Confirmed(*id), "unique external ID")
            }
            [(_, false, false)] => (MatchState::Excluded, "disabled radio or marker"),
            [] if candidates.is_empty() => {
                (MatchState::Unmatched, "no identity, name or nearby radio")
            }
            [] => (MatchState::Ambiguous, "name or distance needs confirmation"),
            _ => (
                MatchState::Ambiguous,
                "conflicting or duplicate external ID",
            ),
        };
        review.stations.insert(
            station,
            MatchProposal {
                state,
                reason,
                candidates,
                position,
            },
        );
    }
    cancel.check()?;
    Ok(review)
}

#[derive(Clone, Default, PartialEq)]
pub struct ModelSnapshot {
    pub propagation: PropagationSettings,
    pub land_cover: LandCoverConfig,
}

/// Keep the original observations unchanged. Indices refer only to the
/// reception vector in this snapshot, never to persisted station IDs.
pub struct MatchedStudy {
    pub data: Option<super::score::FieldData>,
    pub records: Arc<ObservationSet>,
    pub network: MeshNetwork,
    pub model: ModelSnapshot,
    pub review: Arc<Review>,
    approved: LocalStudy,
    pub track_positions: Arc<BTreeMap<usize, Position>>,
}

impl MatchedStudy {
    pub(super) fn validate_score_input(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(), AnalysisError> {
        self.review.validate(&self.approved)?;
        if self.records.manifest.sha256 != self.review.source
            || !self.inputs_current(&self.network, &self.model, cancel)?
        {
            return Err(invalid(
                "Recording or reviewed network changed. Review stations again.",
            ));
        }
        Ok(())
    }

    pub fn inputs_current(
        &self,
        network: &MeshNetwork,
        model: &ModelSnapshot,
        cancel: &CancellationToken,
    ) -> Result<bool, AnalysisError> {
        cancel.check()?;
        Ok(model == &self.model
            && network.config.ambient_noise == self.network.config.ambient_noise
            && network_digest(network, cancel, DigestLayout::Current)? == self.review.network)
    }

    pub fn approved(&self) -> &LocalStudy {
        &self.approved
    }

    pub fn with_bindings(&self, approved: LocalStudy) -> Result<Self, AnalysisError> {
        self.review.validate(&approved)?;
        Ok(Self {
            data: self.data.clone(),
            records: self.records.clone(),
            network: self.network.clone(),
            model: self.model.clone(),
            review: self.review.clone(),
            approved,
            track_positions: self.track_positions.clone(),
        })
    }

    /// Early v1 files hashed whole profiles or included map labels. Accept a matching
    /// original fingerprint once and upgrade it on the next explicit save.
    pub fn restore(
        &self,
        mut saved: LocalStudy,
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        cancel.check()?;
        if saved.network != self.review.network
            && saved.source == self.review.source
            && (saved.network
                == network_digest(&self.network, cancel, DigestLayout::WithShortname)?
                || saved.network
                    == network_digest(&self.network, cancel, DigestLayout::WholeProfile)?)
        {
            saved.network = self.review.network;
        }
        self.with_bindings(saved)
    }

    pub fn summary(&self) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::from([
            ("Accepted", 0),
            ("Ambiguous", 0),
            ("Excluded", 0),
            ("Unmatched", 0),
        ]);
        for (station, row) in &self.review.stations {
            let state = self.approved.state(station, row);
            let category = match state {
                MatchState::Confirmed(_) => "Accepted",
                MatchState::Ambiguous => "Ambiguous",
                MatchState::Excluded => "Excluded",
                MatchState::Unmatched => "Unmatched",
            };
            *counts.entry(category).or_default() += 1;
            if !matches!(state, MatchState::Confirmed(_)) {
                let reason = if self.approved.bindings.contains_key(station) {
                    "excluded by reviewer"
                } else {
                    row.reason
                };
                *counts.entry(reason).or_default() += 1;
            }
        }
        counts
    }
    pub fn new(
        records: Arc<ObservationSet>,
        network: MeshNetwork,
        model: ModelSnapshot,
        saved: Option<LocalStudy>,
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        let review = Arc::new(propose_matches(&records, &network, cancel)?);
        let approved = review.local_study();
        review.validate(&approved)?;
        let study = Self {
            data: None,
            records,
            network,
            model,
            review,
            approved,
            track_positions: Default::default(),
        };
        if let Some(saved) = saved {
            study.restore(saved, cancel)
        } else {
            Ok(study)
        }
    }
    pub fn node_id(&self, station: &str) -> Option<NodeId> {
        let row = self.review.stations.get(station)?;
        match self.approved.state(station, row) {
            MatchState::Confirmed(id) => Some(id),
            _ => None,
        }
    }
    /// Exact timestamp only. Missing samples, gaps, duplicate times (including
    /// across segments) and planned routes cannot supply a receiver position.
    pub fn with_track(
        mut self,
        receiver: &str,
        track: &StudyRoute,
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        let metadata = &self.records.manifest.metadata;
        if track.origin != RouteOrigin::Track
            || metadata.position_accuracy_m.is_none()
            || metadata.clock_error_ms.is_none()
        {
            return Err(invalid(
                "Choose a recorded track and declare position and clock bounds.",
            ));
        }
        let mut times = BTreeMap::new();
        for segment in &track.segments {
            for sample in &segment.samples {
                cancel.check()?;
                let Some(time) = &sample.time else { continue };
                let at = super::timestamp(time, 1).map_err(|_| invalid("Invalid track time."))?;
                times
                    .entry(at)
                    .and_modify(|p| *p = None)
                    .or_insert(Some((sample.lat, sample.lon)));
            }
        }
        let mut joined = BTreeMap::new();
        for (i, rx) in self.records.receptions.iter().enumerate() {
            cancel.check()?;
            if rx.receiver == receiver
                && rx.event.position.is_none()
                && let Some(time) = rx.event.at
                && let Some(Some(pt)) = times.get(&time)
            {
                joined.insert(i, *pt);
            }
        }
        if joined.is_empty() {
            return Err(invalid(
                "No unique exact track timestamps for this receiver's missing positions.",
            ));
        }
        self.track_positions = Arc::new(joined);
        Ok(self)
    }
    /// Unknown accuracy or excessive uncertainty excludes a position even if
    /// its observer is bound. Callers supply the metric's own acceptable bounds.
    pub fn receiver_position(
        &self,
        index: usize,
        max_error_m: f64,
        max_clock_ms: f64,
    ) -> Option<Position> {
        let rx = self.records.receptions.get(index)?;
        self.node_id(&rx.receiver)?;
        let m = &self.records.manifest.metadata;
        if !(m.position_accuracy_m? <= max_error_m && m.clock_error_ms? <= max_clock_ms) {
            return None;
        }
        rx.event
            .position
            .or_else(|| self.track_positions.get(&index).copied())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Privacy {
    pub pseudonymize: bool,
    pub omit_coordinates: bool,
}
impl Default for Privacy {
    fn default() -> Self {
        Self {
            pseudonymize: true,
            omit_coordinates: true,
        }
    }
}

impl MatchedStudy {
    /// A narrow allowlist keeps metadata, hardware, project IDs, timestamps,
    /// file paths, raw observations and track history out of the export.
    pub fn station_export(
        &self,
        privacy: Privacy,
        cancel: &CancellationToken,
    ) -> Result<String, AnalysisError> {
        let mut rows = Vec::new();
        for (index, (station, row)) in self.review.stations.iter().enumerate() {
            cancel.check()?;
            let label = if privacy.pseudonymize {
                format!("Station {}", index + 1)
            } else {
                station.clone()
            };
            let state = match self.approved.state(station, row) {
                MatchState::Confirmed(_) => "accepted",
                MatchState::Ambiguous => "ambiguous",
                MatchState::Unmatched => "unmatched",
                MatchState::Excluded => "excluded",
            };
            let mut entry = serde_json::json!({"station":label,"state":state});
            if !privacy.omit_coordinates {
                entry["wgs84_lat_lon_deg"] = serde_json::json!(row.position);
            }
            rows.push(entry);
        }
        serde_json::to_string(&serde_json::json!({"version":1,"stations":rows}))
            .map_err(|_| invalid("Could not prepare station export."))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ImportRequest, import_observations};
    use super::*;
    use crate::analysis::jobs::CancellationToken;
    use crate::graph::{models::NodeProfile, routing::MeshNetwork};

    #[test]
    fn observation_match_ambient_noise_change_and_undo() {
        let cancel = CancellationToken::new();
        let records = import_observations(
            &ImportRequest::csv(b"event,event_id,sender,receiver\nreception,r,sender,listener"),
            &cancel,
        )
        .unwrap()
        .set;
        let mut network = MeshNetwork::new();
        let study = MatchedStudy::new(
            Arc::new(records),
            network.analysis_source_snapshot(),
            Default::default(),
            None,
            &cancel,
        )
        .unwrap();
        let current =
            |mesh: &MeshNetwork| study.inputs_current(mesh, &study.model, &cancel).unwrap();
        let original = network.config.ambient_noise.clone();
        assert!(current(&network));
        network.config.ambient_noise.shared_band_occupancy_enabled =
            !original.shared_band_occupancy_enabled;
        assert!(!current(&network));
        network.config.ambient_noise = original.clone();
        assert!(current(&network));
        network
            .config
            .ambient_noise
            .shared_band_occupancy_db
            .insert("902-928 MHz ISM".into(), 23.);
        assert!(!current(&network));
        network.config.ambient_noise = original;
        assert!(current(&network));
    }

    #[test]
    fn observation_match_saved_review_ignores_display_and_links() {
        let cancel = CancellationToken::new();
        let records = Arc::new(
            import_observations(
                &ImportRequest::csv(b"event,event_id,sender,receiver\nreception,r,sender,listener"),
                &cancel,
            )
            .unwrap()
            .set,
        );
        let mut network = MeshNetwork::new();
        let mut node = NodeProfile {
            id: 8,
            ..Default::default()
        };
        network.add_node(node.clone());
        network.add_node(NodeProfile {
            id: 10,
            ..Default::default()
        });
        let mut saved = propose_matches(&records, &network, &cancel)
            .unwrap()
            .local_study();
        saved.bindings.insert("listener".into(), Some(8));
        let bytes = serde_json::to_vec(&saved).unwrap();
        let mut legacy = saved.clone();
        legacy.network = network_digest(&network, &cancel, DigestLayout::WholeProfile).unwrap();
        let upgraded = MatchedStudy::new(
            records.clone(),
            network.analysis_source_snapshot(),
            Default::default(),
            Some(legacy),
            &cancel,
        )
        .unwrap();
        assert_eq!(upgraded.node_id("listener"), Some(8));
        assert_eq!(upgraded.approved().network, saved.network);
        let reopen = |mesh: &MeshNetwork| {
            MatchedStudy::new(
                records.clone(),
                mesh.analysis_source_snapshot(),
                Default::default(),
                Some(serde_json::from_slice(&bytes).unwrap()),
                &cancel,
            )
        };
        network.add_link(crate::graph::models::DirectedLink {
            source_id: 8,
            target_id: 10,
            path_loss_db: 50.,
            snr_db: 4.,
            rsl_dbm: -60.,
            receiver_noise: None,
            provenance: Default::default(),
        });
        assert_eq!(reopen(&network).unwrap().node_id("listener"), Some(8));
        network.clear_links();
        node.hidden = true;
        network.add_node(node.clone());
        assert_eq!(reopen(&network).unwrap().node_id("listener"), Some(8));
        node.range_circles = Some(Default::default());
        network.add_node(node.clone());
        assert_eq!(reopen(&network).unwrap().node_id("listener"), Some(8));
        node.shortname = Some("Map label".into());
        network.add_node(node.clone());
        assert!(
            upgraded
                .inputs_current(&network, &upgraded.model, &cancel)
                .unwrap()
        );
        assert_eq!(reopen(&network).unwrap().node_id("listener"), Some(8));
        let mut previous = saved.clone();
        previous.network = network_digest(&network, &cancel, DigestLayout::WithShortname).unwrap();
        assert_ne!(previous.network, saved.network);
        let migrated = MatchedStudy::new(
            records.clone(),
            network.analysis_source_snapshot(),
            Default::default(),
            Some(previous),
            &cancel,
        )
        .unwrap();
        assert_eq!(migrated.approved().network, saved.network);
        for altered in [
            NodeProfile {
                lat: 0.001,
                ..node.clone()
            },
            NodeProfile {
                tx_power_dbm: Some(10.),
                ..node.clone()
            },
            NodeProfile {
                attributes: [("field_id".into(), "different".into())].into(),
                ..node.clone()
            },
        ] {
            network.add_node(altered);
            assert!(reopen(&network).is_err());
        }
    }

    #[test]
    fn observation_match_study_decode_rejects_duplicate_and_excessive_keys() {
        let digest = serde_json::to_string(&[0u8; 32]).unwrap();
        let decode = |fields: &str| {
            serde_json::from_str::<LocalStudy>(&format!(
                r#"{{"version":1,"source":{digest},"network":{digest},"bindings":{{{fields}}}}}"#
            ))
        };
        assert!(decode(r#""a":1,"a":2"#).is_err());
        assert!(decode(&format!(r#""{}":1"#, "a".repeat(257))).is_err());
        let mut keys = (0..4096)
            .map(|i| format!(r#""{i}":null"#))
            .collect::<Vec<_>>();
        assert!(decode(&keys.join(",")).is_ok());
        keys.push(r#""extra":1"#.into());
        assert!(decode(&keys.join(",")).is_err());
        let valid = decode(&format!(r#""{}":1"#, "a".repeat(256))).unwrap();
        let encoded = serde_json::to_vec(&valid).unwrap();
        let cancel = CancellationToken::new();
        assert_eq!(
            LocalStudy::decode(&encoded, &cancel).unwrap().bindings,
            valid.bindings
        );
        let mut future = valid;
        future.version = 2;
        assert!(LocalStudy::decode(&serde_json::to_vec(&future).unwrap(), &cancel).is_err());
        assert!(LocalStudy::decode(&vec![b' '; super::super::MAX_BYTES + 1], &cancel).is_err());
        assert!(
            LocalStudy::decode(format!(r#""{}""#, "x".repeat(1537)).as_bytes(), &cancel).is_err()
        );
        cancel.cancel();
        assert!(matches!(
            LocalStudy::decode(&encoded, &cancel),
            Err(AnalysisError::Canceled)
        ));
    }

    #[test]
    fn observation_match_export_flags_are_independent_and_project_remains_private() {
        let cancel = CancellationToken::new();
        let source=ImportRequest::csv(b"event,event_id,sender,receiver,lat_deg,lon_deg,metadata\nreception,r,private-alpha,private-beta,12.34567,43.21098,field-secret");
        let records = Arc::new(import_observations(&source, &cancel).unwrap().set);
        let mesh = MeshNetwork::new();
        let study = MatchedStudy::new(
            records,
            mesh.analysis_source_snapshot(),
            Default::default(),
            None,
            &cancel,
        )
        .unwrap();
        for pseudonymize in [false, true] {
            for omit_coordinates in [false, true] {
                let json = study
                    .station_export(
                        Privacy {
                            pseudonymize,
                            omit_coordinates,
                        },
                        &cancel,
                    )
                    .unwrap();
                assert_eq!(json.contains("private-beta"), !pseudonymize);
                assert_eq!(json.contains("12.34567"), !omit_coordinates);
                assert_eq!(json.contains("43.21098"), !omit_coordinates);
                assert!(!json.contains("field-secret"));
            }
        }
        let project = serde_json::to_string(&mesh.to_state()).unwrap();
        for private in [
            "private-alpha",
            "private-beta",
            "12.34567",
            "43.21098",
            "field-secret",
        ] {
            assert!(!project.contains(private));
        }
    }

    #[test]
    fn observation_match_bound_track_private_export_and_binding_roundtrip() {
        use crate::analysis::route_input::{RouteSource, read_routes};
        let cancel = CancellationToken::new();
        let mut request=ImportRequest::csv(b"event,event_id,sender,receiver,time,metadata\nreception,r,alpha,beta,2026-01-01T00:00:00Z,secret\nreception,s,alpha,beta,2026-01-01T00:00:01Z,secret\nreception,t,alpha,beta,2026-01-01T00:00:02Z,secret");
        request.metadata.position_accuracy_m = Some(7.);
        request.metadata.clock_error_ms = Some(25.);
        let source = Arc::new(import_observations(&request, &cancel).unwrap().set);
        let mut network = MeshNetwork::new();
        network.add_node(NodeProfile {
            id: 1234,
            attributes: [("field_id".into(), "alpha".into())].into(),
            ..Default::default()
        });
        network.add_node(NodeProfile {
            id: 5678,
            ..Default::default()
        });
        let study = MatchedStudy::new(source, network, Default::default(), None, &cancel).unwrap();
        assert_eq!(study.node_id("alpha"), Some(1234));
        let mut saved = study.approved().clone();
        saved.bindings.insert("beta".into(), Some(1234));
        assert!(study.with_bindings(saved.clone()).is_err());
        saved.bindings.insert("beta".into(), Some(5678));
        saved.version += 1;
        assert!(study.with_bindings(saved.clone()).is_err());
        saved.version = 1;
        let decoded = serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
        let study = study.with_bindings(decoded).unwrap();
        assert_eq!(study.node_id("beta"), Some(5678));
        assert_eq!(study.receiver_position(0, 7., 25.), None);
        let routes = read_routes(
            &RouteSource::Gpx(
                r#"<gpx><trk>
          <trkseg><trkpt lat="1" lon="2"><time>2026-01-01T00:00:00Z</time></trkpt></trkseg>
          <trkseg><trkpt lat="3" lon="4"><time>2026-01-01T00:00:02Z</time></trkpt>
          <trkpt lat="5" lon="6"><time>2026-01-01T00:00:02Z</time></trkpt></trkseg>
        </trk></gpx>"#,
            ),
            &cancel,
        )
        .unwrap();
        let study = study.with_track("beta", &routes[0], &cancel).unwrap();
        assert_eq!(study.receiver_position(0, 7., 25.), Some((1., 2.)));
        assert_eq!(study.receiver_position(0, 6., 25.), None);
        assert_eq!(study.receiver_position(0, 7., 24.), None);
        assert_eq!(study.receiver_position(1, 7., 25.), None);
        assert_eq!(study.receiver_position(2, 7., 25.), None);
        assert!(study.records.receptions[0].event.position.is_none());
        let export = study.station_export(Privacy::default(), &cancel).unwrap();
        for forbidden in ["alpha", "beta", "1234", "5678", "secret", "lat_lon", "2026"] {
            assert!(!export.contains(forbidden));
        }
        let detailed = study
            .station_export(
                Privacy {
                    pseudonymize: false,
                    omit_coordinates: false,
                },
                &cancel,
            )
            .unwrap();
        assert!(
            detailed.contains("beta")
                && detailed.contains("wgs84_lat_lon_deg")
                && !detailed.contains("secret")
        );
        let exported: serde_json::Value = serde_json::from_str(&detailed).unwrap();
        let receiver = exported["stations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["station"] == "beta")
            .unwrap();
        assert_eq!(
            receiver.get("wgs84_lat_lon_deg"),
            Some(&serde_json::Value::Null)
        );
        cancel.cancel();
        assert!(study.station_export(Privacy::default(), &cancel).is_err());
        assert!(propose_matches(&study.records, &study.network, &cancel).is_err());
    }

    #[test]
    fn observation_match_conflict() {
        let cancel = CancellationToken::new();
        let records = |bytes| {
            import_observations(&ImportRequest::csv(bytes), &cancel)
                .unwrap()
                .set
        };
        let source =
            records(b"event,event_id,sender,receiver,lat_deg,lon_deg\nreception,r,a,North,1,2");
        let network = |height| {
            let mut mesh = MeshNetwork::new();
            for id in [12, 90] {
                mesh.add_node(NodeProfile {
                    id,
                    name: "North".into(),
                    lat: 1.,
                    lon: 2. + f64::from(id) / 1e6,
                    antenna_height_agl: Some(height),
                    ..Default::default()
                });
            }
            mesh
        };
        let mesh = network(2.);
        let ambiguous = propose_matches(&source, &mesh, &cancel).unwrap();
        assert_eq!(ambiguous.auto_matches.len(), 0);
        let row = &ambiguous.stations["North"];
        assert_eq!(row.state, MatchState::Ambiguous);
        assert_eq!(row.candidates.len(), 2);
        let mut saved = ambiguous.local_study();
        saved.bindings.insert("North".into(), Some(90));
        assert!(ambiguous.validate(&saved).is_ok());
        let changed = records(b"event,event_id,sender,receiver\nreception,s,a,North");
        assert!(
            propose_matches(&changed, &mesh, &cancel)
                .unwrap()
                .validate(&saved)
                .is_err()
        );
        assert!(
            propose_matches(&source, &network(3.), &cancel)
                .unwrap()
                .validate(&saved)
                .is_err()
        );
        let mut conflict = MeshNetwork::new();
        conflict.add_node(NodeProfile {
            id: 12,
            attributes: [
                ("waev_id".into(), "000000000000000A".into()),
                (
                    "public_key".into(),
                    format!("000000000000000B{}", "0".repeat(48)),
                ),
            ]
            .into(),
            ..Default::default()
        });
        let waev = import_observations(
            &ImportRequest {
                format: super::super::SourceFormat::WaevV1,
                ..ImportRequest::csv(include_bytes!(
                    "../../../../../tests/fixtures/waev-directional.json"
                ))
            },
            &cancel,
        )
        .unwrap()
        .set;
        let review = propose_matches(&waev, &conflict, &cancel).unwrap();
        assert!(review.auto_matches.is_empty());
        assert_eq!(
            review.stations["000000000000000A"].state,
            MatchState::Ambiguous
        );
    }
}
