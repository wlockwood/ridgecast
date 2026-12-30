//! One predeclared receiver adjustment per recording. Run on a worker.
//! Membership depends on identifiers and times only, never on signal levels.
mod exposure;
use super::{
    Event, ObservationSet,
    matching::MatchedStudy,
    score::{FieldReport, score_unpublished},
};
use crate::{
    analysis::{
        jobs::{AnalysisError, CancellationToken},
        waev_solver::{assign_folds, unordered_pair},
    },
    graph::models::NodeId,
};
pub use exposure::{Pending, recording_spent};
use exposure::{Reservation, View};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

type Fingerprint = [u8; 32];
type Outcome<T> = Result<T, AnalysisError>;
const LIMIT: usize = 16_384;
const CAP_DB: f64 = 12.;

fn invalid(message: &str) -> AnalysisError {
    AnalysisError::InvalidInput(message.into())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Question {
    #[default]
    Pairs,
    Sites,
    LaterDays,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelVariant {
    ReceiverMedian12Db,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Group {
    Pair(NodeId, NodeId),
    Site(u32),
    Standalone(NodeId),
    UtcDay(i64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fold {
    Training(Group),
    Withheld(Group),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Exclusion {
    Unmatched,
    OutsideScope,
    TimeUnknown,
    AmbiguousExchange,
    DuplicateAttempt,
    NoPrediction,
    NoStrength,
    DifferentChannel,
    InvalidPower,
}

type Membership = Result<Fold, Exclusion>;

/// Immutable v1 membership in source order. A fold is not an eligibility
/// decision. Delivery still requires a verified attempt and monitoring window.
pub struct Holdout {
    source: Arc<ObservationSet>,
    data: Option<super::score::DataVersion>,
    buildings: Option<Arc<crate::engine::buildings::Surface>>,
    receiver: NodeId,
    question: Question,
    receptions: Vec<Membership>,
    transmissions: Vec<Membership>,
    digest: Fingerprint,
}

impl Holdout {
    pub const VERSION: u32 = 1;

    pub fn receptions(&self) -> &[Membership] {
        &self.receptions
    }
    pub fn transmissions(&self) -> &[Membership] {
        &self.transmissions
    }
    pub fn digest(&self) -> Fingerprint {
        self.digest
    }
    pub fn question(&self) -> Question {
        self.question
    }
    pub fn receiver(&self) -> NodeId {
        self.receiver
    }
    pub fn belongs_to(&self, source: &ObservationSet) -> bool {
        std::ptr::eq(self.source.as_ref(), source)
    }

    pub fn freeze(
        study: &MatchedStudy,
        receiver: NodeId,
        question: Question,
        cancel: &CancellationToken,
    ) -> Outcome<Self> {
        study.validate_score_input(cancel)?;
        let set = &study.records;
        if set.receptions.len() + set.transmissions.len() > LIMIT {
            return Err(invalid(
                "Holdout v1 supports up to 16384 receptions and transmissions combined.",
            ));
        }
        let site = |id| {
            study
                .network
                .get_node(id)
                .and_then(|n| n.radio.site)
                .map_or(Group::Standalone(id), Group::Site)
        };
        let group = |sender: Option<&str>, target: &str, event: &Event| {
            let a = sender
                .and_then(|s| study.node_id(s))
                .ok_or(Exclusion::Unmatched)?;
            let b = study.node_id(target).ok_or(Exclusion::Unmatched)?;
            if a == b || (a != receiver && b != receiver) {
                return Err(Exclusion::OutsideScope);
            }
            Ok(match question {
                Question::Pairs => {
                    let (a, b) = unordered_pair(a, b);
                    Group::Pair(a, b)
                }
                Question::Sites => {
                    let peer = site(if a == receiver { b } else { a });
                    if peer == site(receiver) {
                        return Err(Exclusion::OutsideScope);
                    }
                    peer
                }
                Question::LaterDays => {
                    let at = event.at.ok_or(Exclusion::TimeUnknown)?;
                    let ms = set
                        .manifest
                        .metadata
                        .clock_error_ms
                        .filter(|ms| (0.0..=1000.).contains(ms))
                        .ok_or(Exclusion::TimeUnknown)?;
                    // Leave the full D3 send/receive horizon clear even for a
                    // partial report with no packet ID.
                    let u = 2_000_000_000 + (ms * 2_000_000.).ceil() as i128;
                    let ns = at.timestamp() as i128 * 1_000_000_000
                        + at.timestamp_subsec_nanos() as i128;
                    let day = |t: i128| t.div_euclid(86_400_000_000_000) as i64;
                    if day(ns - u) != day(ns + u) {
                        return Err(Exclusion::TimeUnknown);
                    }
                    Group::UtcDay(day(ns))
                }
            })
        };

        let mut groups = BTreeMap::new();
        let mut events = Vec::new();
        let mut counts = BTreeMap::new();
        let rows = set
            .receptions
            .iter()
            .map(|r| (r.sender.as_deref(), r.receiver.as_str(), &r.event, false))
            .chain(
                set.transmissions
                    .iter()
                    .map(|t| (Some(t.sender.as_str()), t.receiver.as_str(), &t.event, true)),
            );
        for (sender, target, event, sent) in rows {
            cancel.check()?;
            let key = group(sender, target, event);
            if let Ok(g) = key {
                groups.insert(g, 0);
            }
            let packet = event.packet_id.as_deref();
            let attempt = packet
                .zip(event.attempt_id.as_deref())
                .map(|id| (sent, sender, target, id));
            if let Some(id) = attempt {
                *counts.entry(id).or_insert(0usize) += 1;
            }
            events.push((key, packet, attempt));
        }
        if question == Question::LaterDays {
            let first = groups.len() - groups.len().div_ceil(5);
            for (i, f) in groups.values_mut().enumerate() {
                *f = usize::from(i < first);
            }
        } else {
            assign_folds(&mut groups);
        }
        // A packet can have several senders, recipients and attempts. Conservatively
        // exclude the entire identity if it would span independent groups,
        // including two groups on the same side of the split.
        let mut packet_groups = BTreeMap::new();
        let mut disputed = BTreeSet::new();
        for &(key, packet, _) in &events {
            cancel.check()?;
            if let (Ok(g), Some(p)) = (key, packet)
                && *packet_groups.entry(p).or_insert(g) != g
            {
                disputed.insert(p);
            }
        }
        let mut receptions = Vec::new();
        for (key, packet, attempt) in events {
            cancel.check()?;
            receptions.push(key.and_then(|g| {
                if packet.is_some_and(|p| disputed.contains(p)) {
                    Err(Exclusion::AmbiguousExchange)
                } else if attempt.is_some_and(|id| counts[&id] > 1) {
                    Err(Exclusion::DuplicateAttempt)
                } else if groups[&g] == 0 {
                    Ok(Fold::Withheld(g))
                } else {
                    Ok(Fold::Training(g))
                }
            }));
        }
        let transmissions = receptions.split_off(set.receptions.len());
        let mut hash = Sha256::new();
        // Clutter maps use randomized iteration order. Canonicalize settings
        // before hashing so identical inputs have the same digest on reload.
        let mut model = serde_json::to_value((
            &study.model.propagation,
            &study.model.land_cover,
            &study.network.config.ambient_noise,
        ))
        .map_err(|_| invalid("Cannot identify the baseline model."))?;
        model.sort_all_objects();
        serde_json::to_writer(
            &mut hash,
            &(
                Self::VERSION,
                receiver,
                question,
                study.approved(),
                model,
                &*study.track_positions,
                set.manifest.metadata.clock_error_ms,
                set.manifest.metadata.position_accuracy_m,
                &receptions,
                &transmissions,
            ),
        )
        .map_err(|_| invalid("Cannot identify the frozen inputs."))?;
        cancel.check()?;
        Ok(Self {
            source: set.clone(),
            data: study.data.as_ref().map(super::score::FieldData::version),
            buildings: study.model.propagation.point_buildings.clone(),
            receiver,
            question,
            receptions,
            transmissions,
            digest: hash.finalize().into(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairedErrors {
    pub baseline_mae_db: f64,
    pub candidate_mae_db: f64,
    pub gain_db: f64,
    pub cluster_standard_error_db: f64,
    pub worst_group_gain_db: f64,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fit {
    pub training_groups: usize,
    pub withheld_groups: usize,
    pub training_rows: usize,
    pub withheld_rows: usize,
    pub excluded: usize,
    pub offset_db: Option<f64>,
    pub errors: Option<PairedErrors>,
}

impl Fit {
    pub fn inspected(&self) -> bool {
        self.training_rows > 0 || self.withheld_rows > 0
    }

    pub fn improved(&self) -> bool {
        self.errors.is_some_and(|e| e.worst_group_gain_db > 0.)
    }
}

fn channel_hz(mhz: f64) -> u64 {
    (mhz * 1e6).round() as u64
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prediction {
    pub endpoints: [NodeId; 2],
    pub fold: Fold,
    pub frequency_mhz: f64,
    pub measured_dbm: f64,
    pub baseline_dbm: f64,
    pub candidate_dbm: Option<f64>,
}

type Row = Result<Prediction, Exclusion>;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Summary {
    pub version: u32,
    pub source_sha256: Fingerprint,
    pub split_sha256: Fingerprint,
    pub baseline_sha256: Fingerprint,
    pub model: crate::engine::propagation::PropagationModel,
    pub evaluated_unix_seconds: u64,
    pub question: Question,
    pub receiver: NodeId,
    pub hypothesis: ModelVariant,
    pub clock_error_ms: Option<f64>,
    pub position_accuracy_m: Option<f64>,
    pub fit: Fit,
}

pub struct ValidationReport {
    pub summary: Summary,
    pub rows: Vec<Row>,
    pub data: Option<super::score::DataVersion>,
    historical: bool,
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_unstable_by(f64::total_cmp);
    values[(values.len() - 1) / 2].midpoint(values[values.len() / 2])
}

fn fit(rows: &mut [Row], cancel: &CancellationToken) -> Outcome<Fit> {
    let mut training = BTreeMap::<_, Vec<_>>::new();
    let mut held = BTreeMap::new();
    let mut result = Fit {
        training_groups: 0,
        withheld_groups: 0,
        training_rows: 0,
        withheld_rows: 0,
        excluded: 0,
        offset_db: None,
        errors: None,
    };
    for row in rows.iter() {
        cancel.check()?;
        match row {
            Err(_) => result.excluded += 1,
            Ok(r) => match r.fold {
                Fold::Training(g) => {
                    training
                        .entry(g)
                        .or_default()
                        .push(r.measured_dbm - r.baseline_dbm);
                    result.training_rows += 1;
                }
                Fold::Withheld(g) => {
                    held.insert(g, (0., 0., 0usize));
                    result.withheld_rows += 1;
                }
            },
        }
    }
    result.training_groups = training.len();
    result.withheld_groups = held.len();
    if training.keys().any(|g| held.contains_key(g)) {
        return Err(invalid("Overlapping training and evaluation groups."));
    }
    if training.len() < 4 || held.len() < 2 {
        return Ok(result);
    }
    let mut offsets = Vec::new();
    for values in training.values_mut() {
        cancel.check()?;
        offsets.push(median(values));
    }
    let offset = median(&mut offsets).clamp(-CAP_DB, CAP_DB);
    result.offset_db = Some(offset);
    for row in rows.iter_mut().flatten() {
        cancel.check()?;
        let adjusted = row.baseline_dbm + offset;
        row.candidate_dbm = Some(adjusted);
        if let Fold::Withheld(group) = row.fold {
            let (base, candidate, n) = held.entry(group).or_default();
            *base += (row.baseline_dbm - row.measured_dbm).abs();
            *candidate += (adjusted - row.measured_dbm).abs();
            *n += 1;
        }
    }
    // Equal weight per cluster, even if one radio logged thousands of copies.
    let n = held.len() as f64;
    let (mut baseline, mut candidate, mut m2, mut mean) = (0., 0., 0., 0.);
    let mut worst = f64::INFINITY;
    for (i, (a, b, count)) in held.into_values().enumerate() {
        cancel.check()?;
        let (a, b) = (a / count as f64, b / count as f64);
        baseline += a / n;
        candidate += b / n;
        let gain = a - b;
        worst = worst.min(gain);
        let delta = gain - mean;
        mean += delta / (i + 1) as f64;
        m2 += delta * (gain - mean);
    }
    result.errors = Some(PairedErrors {
        baseline_mae_db: baseline,
        candidate_mae_db: candidate,
        gain_db: mean,
        worst_group_gain_db: worst,
        cluster_standard_error_db: (m2 / ((n - 1.) * n)).sqrt(),
    });
    Ok(result)
}

/// Publish a paired traffic comparison under the same single-use rule as a fit.
pub(crate) fn publish_replay<T: Send + 'static>(
    set: &ObservationSet,
    report: T,
    cancel: &CancellationToken,
) -> Outcome<T> {
    let reservation = Reservation::acquire(set.manifest.sha256, View::Both, true)?;
    Pending::new(report, reservation, cancel, None).publish(None)
}

/// Prepare a normal comparison without revealing the residuals until accepted.
pub fn prepare_comparison(
    study: &MatchedStudy,
    cancel: &CancellationToken,
) -> Outcome<Pending<FieldReport>> {
    cancel.check()?;
    let report = score_unpublished(study, cancel)?;
    let data = report.data;
    // Keep delivery and RSSI evidence separate. A paired replay requires
    // both views to be fresh, while a receiver adjustment only needs RSSI.
    let view = match (!report.groups.is_empty(), report.delivery.eligible != 0) {
        (true, true) => Some(View::Both),
        (true, false) => Some(View::Rssi),
        (false, true) => Some(View::Delivery),
        (false, false) => None,
    };
    let reservation = view
        .map(|view| Reservation::acquire(study.records.manifest.sha256, view, false))
        .transpose()?
        .flatten();
    Ok(Pending::new(report, reservation, cancel, Some(data)))
}

pub fn validate_fit(
    study: &MatchedStudy,
    split: &Holdout,
    candidates: &[ModelVariant],
    cancel: &CancellationToken,
) -> Outcome<ValidationReport> {
    prepare_fit(study, split, candidates, cancel)?
        .publish(study.data.as_ref().map(super::score::FieldData::version))
}

pub fn prepare_fit(
    study: &MatchedStudy,
    split: &Holdout,
    candidates: &[ModelVariant],
    cancel: &CancellationToken,
) -> Outcome<Pending<ValidationReport>> {
    cancel.check()?;
    let &[hypothesis] = candidates else {
        return Err(invalid("Predeclare exactly one receiver hypothesis."));
    };
    if !split.belongs_to(&study.records)
        || split.buildings != study.model.propagation.point_buildings
        || split.data != study.data.as_ref().map(super::score::FieldData::version)
        || split.digest != Holdout::freeze(study, split.receiver, split.question, cancel)?.digest
    {
        return Err(invalid(
            "Holdout inputs changed. Freeze the reviewed study again.",
        ));
    }
    let hz = study
        .network
        .get_node(split.receiver)
        .ok_or_else(|| invalid("Choose a matched receiver."))?
        .radio
        .hz(study.network.frequency_mhz);
    let reservation = Reservation::acquire(split.source.manifest.sha256, View::Rssi, true)?;
    let baseline = score_unpublished(study, cancel)?;
    // A successful cold-cache retry still used a different generation.
    if baseline.data != split.data {
        return Err(invalid(
            "Cache changed after the split was frozen. Retry validation.",
        ));
    }
    let mut identity = Sha256::new();
    identity.update(split.digest);
    let mut rows = Vec::with_capacity(baseline.rows.len());
    for (row, &membership) in baseline.rows.iter().zip(&split.receptions) {
        cancel.check()?;
        // Retain a reproducible fingerprint of effective paths and source
        // identities without writing precise locations or local cache paths.
        if let Ok(p) = &row.prediction {
            serde_json::to_writer(
                &mut identity,
                &(
                    row.endpoints,
                    p.positions,
                    p.frequency_mhz,
                    &p.method,
                    &p.elevation_sources,
                    p.eirp_dbm,
                    p.calibration_db,
                    p.path_loss_db,
                    p.receive_gain_dbi,
                    p.receive_loss_db,
                    p.received_dbm,
                ),
            )
            .map_err(|_| invalid("Cannot identify the baseline prediction."))?;
        }
        rows.push(membership.and_then(|fold| {
            let endpoints = row.endpoints.ok_or(Exclusion::Unmatched)?;
            if endpoints[1] != split.receiver {
                return Err(Exclusion::OutsideScope);
            }
            let p = row
                .prediction
                .as_ref()
                .map_err(|_| Exclusion::NoPrediction)?;
            if channel_hz(p.frequency_mhz) != hz {
                return Err(Exclusion::DifferentChannel);
            }
            let measured_dbm = row.measured_dbm.ok_or(Exclusion::NoStrength)?;
            if !valid_dbm(measured_dbm) || !valid_dbm(p.received_dbm) {
                return Err(Exclusion::InvalidPower);
            }
            Ok(Prediction {
                endpoints,
                fold,
                frequency_mhz: p.frequency_mhz,
                measured_dbm,
                baseline_dbm: p.received_dbm,
                candidate_dbm: None,
            })
        }));
    }
    let fit = fit(&mut rows, cancel)?;
    let meta = &study.records.manifest;
    let summary = Summary {
        version: Holdout::VERSION,
        source_sha256: meta.sha256,
        split_sha256: split.digest,
        baseline_sha256: identity.finalize().into(),
        model: study.model.propagation.model,
        evaluated_unix_seconds: baseline.evaluated_unix_seconds,
        question: split.question,
        receiver: split.receiver,
        hypothesis,
        clock_error_ms: meta.metadata.clock_error_ms,
        position_accuracy_m: meta.metadata.position_accuracy_m,
        fit,
    };
    cancel.check()?;
    if study.data.as_ref().map(super::score::FieldData::version) != baseline.data {
        return Err(invalid(
            "Cache changed during validation. Retry with stable data.",
        ));
    }
    let reservation = reservation.filter(|_| summary.fit.inspected());
    Ok(Pending::new(
        ValidationReport {
            summary,
            rows,
            data: baseline.data,
            historical: false,
        },
        reservation,
        cancel,
        Some(split.data),
    ))
}

// Beyond this intentionally broad guard an RSSI field is likely in the wrong
// units. Finite but extreme inputs must not overflow the paired statistics.
fn valid_dbm(value: f64) -> bool {
    (-500.0..=200.0).contains(&value)
}

impl ValidationReport {
    pub fn historical(&self) -> bool {
        self.historical
    }

    /// Scope an explicitly reviewed offset to this scenario and receiver only.
    pub fn preview_dbm(&self, index: usize, reviewed: bool) -> Option<f64> {
        let row = self.rows.get(index)?.as_ref().ok()?;
        if reviewed && !self.historical && self.summary.fit.improved() {
            row.candidate_dbm
        } else {
            Some(row.baseline_dbm)
        }
    }

    /// Private JSON Lines. One summary, one row per reception in source order,
    /// then a digest for accidental damage. This is not a signature.
    pub fn encode(&self, cancel: &CancellationToken) -> Outcome<Vec<u8>> {
        let error = |_| invalid("Cannot serialize validation report.");
        let mut bytes = serde_json::to_vec(&self.summary).map_err(error)?;
        for row in &self.rows {
            cancel.check()?;
            bytes.push(b'\n');
            serde_json::to_writer(&mut bytes, row).map_err(error)?;
        }
        let digest: Fingerprint = Sha256::digest(&bytes).into();
        bytes.push(b'\n');
        serde_json::to_writer(&mut bytes, &digest).map_err(error)?;
        cancel.check()?;
        if bytes.len() > super::MAX_BYTES {
            return Err(invalid("Report exceeds 8 MiB."));
        }
        Ok(bytes)
    }

    /// A saved report is evidence of a spent test, never an actionable fit.
    pub fn reopen(bytes: &[u8], cancel: &CancellationToken) -> Outcome<Self> {
        Self::prepare_reopen(bytes, cancel)?.publish(None)
    }

    pub fn prepare_reopen(bytes: &[u8], cancel: &CancellationToken) -> Outcome<Pending<Self>> {
        cancel.check()?;
        let broken = || invalid("Invalid or incompatible private validation report.");
        if bytes.len() > super::MAX_BYTES {
            return Err(broken());
        }
        let mut parts = bytes.rsplitn(2, |b| *b == b'\n');
        let checksum = parts.next().filter(|l| l.len() <= 256).ok_or_else(broken)?;
        let body = parts.next().ok_or_else(broken)?;
        let claimed: Fingerprint = serde_json::from_slice(checksum).map_err(|_| broken())?;
        let mut hash = Sha256::new();
        for chunk in body.chunks(super::CHUNK) {
            cancel.check()?;
            hash.update(chunk);
        }
        if Fingerprint::from(hash.finalize()) != claimed {
            return Err(broken());
        }
        let mut lines = body.split(|b| *b == b'\n');
        let header = lines
            .next()
            .filter(|l| l.len() <= 2048)
            .ok_or_else(broken)?;
        let summary: Summary = serde_json::from_slice(header).map_err(|_| broken())?;
        if summary.version != Holdout::VERSION
            || summary.clock_error_ms.is_some_and(|v| v < 0.)
            || summary.position_accuracy_m.is_some_and(|v| v < 0.)
        {
            return Err(broken());
        }
        let mut sites = BTreeMap::new();
        let mut frequency_hz = None;
        let (mut last_training, mut first_withheld) = (i64::MIN, i64::MAX);
        let mut rows = Vec::new();
        for line in lines {
            cancel.check()?;
            if rows.len() >= LIMIT || line.len() > 512 {
                return Err(broken());
            }
            let row: Row = serde_json::from_slice(line).map_err(|_| broken())?;
            if let Ok(p) = &row {
                let [peer, receiver] = p.endpoints;
                let hz = channel_hz(p.frequency_mhz);
                if receiver != summary.receiver
                    || peer == receiver
                    || !valid_dbm(p.measured_dbm)
                    || !valid_dbm(p.baseline_dbm)
                    || p.frequency_mhz <= 0.
                    || *frequency_hz.get_or_insert(hz) != hz
                    || p.candidate_dbm != summary.fit.offset_db.map(|d| p.baseline_dbm + d)
                {
                    return Err(broken());
                }
                let (Fold::Training(group) | Fold::Withheld(group)) = p.fold;
                match (summary.question, group) {
                    (Question::Pairs, Group::Pair(a, b))
                        if (a, b) == unordered_pair(peer, receiver) => {}
                    (Question::Sites, Group::Site(_) | Group::Standalone(_)) => {
                        if matches!(group, Group::Standalone(id) if id != peer)
                            || *sites.entry(peer).or_insert(group) != group
                        {
                            return Err(broken());
                        }
                    }
                    (Question::LaterDays, Group::UtcDay(day))
                        if summary.clock_error_ms.is_some_and(|ms| ms <= 1000.) =>
                    {
                        match p.fold {
                            Fold::Training(_) => last_training = last_training.max(day),
                            Fold::Withheld(_) => first_withheld = first_withheld.min(day),
                        }
                        if last_training >= first_withheld {
                            return Err(broken());
                        }
                    }
                    _ => return Err(broken()),
                }
            }
            rows.push(row);
        }
        if fit(&mut rows, cancel)? != summary.fit {
            return Err(broken());
        }
        cancel.check()?;
        let reservation = if summary.fit.inspected() {
            Reservation::acquire(summary.source_sha256, View::Rssi, false)?
        } else {
            None
        };
        Ok(Pending::new(
            Self {
                summary,
                rows,
                data: None,
                historical: true,
            },
            reservation,
            cancel,
            None,
        ))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        analysis::observations::{ImportRequest, import_observations},
        graph::{models::NodeProfile, routing::MeshNetwork},
    };

    fn study(extra: &str) -> MatchedStudy {
        let cancel = CancellationToken::new();
        let mut mesh = MeshNetwork::new();
        mesh.frequency_mhz = 915.;
        let mut csv = String::from(
            "event,event_id,sender,receiver,time,packet_id,attempt_id,rssi_dbm,frequency_mhz,lat_deg,lon_deg\n",
        );
        for id in (1..=12).chain([50]) {
            let mut radio = NodeProfile {
                id,
                lat: 43.5,
                lon: -78.5,
                ..Default::default()
            };
            radio
                .attributes
                .insert("field_id".into(), format!("node{id}"));
            radio.radio.site = Some(if id == 12 { 1 } else { id });
            mesh.add_node(radio);
            if id != 50 {
                csv += &format!(
                    "reception,r{id},node{id},node50,2026-01-{id:02}T12:00:00Z,p{id},1,-74,915,43.5,-78.45\n"
                );
            }
        }
        csv += extra;
        let mut request = ImportRequest::csv(csv.as_bytes());
        request.metadata.clock_error_ms = Some(0.5);
        request.metadata.position_accuracy_m = Some(5.);
        let set = import_observations(&request, &cancel).unwrap().set;
        MatchedStudy::new(set.into(), mesh, Default::default(), None, &cancel).unwrap()
    }

    #[test]
    fn observation_holdout_groups() {
        let study = study(
            "reception,reverse,node50,node1,2026-01-01T13:00:00Z,back,1,-78,915,43.5,-78.5\n",
        );
        let cancel = CancellationToken::new();
        let pairs = Holdout::freeze(&study, 50, Question::Pairs, &cancel).unwrap();
        assert_eq!(pairs.receptions()[0], pairs.receptions()[12]);
        let sites = Holdout::freeze(&study, 50, Question::Sites, &cancel).unwrap();
        assert_eq!(sites.receptions()[0], sites.receptions()[11]);
        let days = Holdout::freeze(&study, 50, Question::LaterDays, &cancel).unwrap();
        assert!(matches!(days.receptions()[0], Ok(Fold::Training(_))));
        assert!(matches!(days.receptions()[11], Ok(Fold::Withheld(_))));
        for split in [pairs, sites, days] {
            let mut training_groups = BTreeSet::new();
            let mut holdout_groups = BTreeSet::new();
            for fold in split.receptions().iter().flatten() {
                match fold {
                    Fold::Training(group) => training_groups.insert(*group),
                    Fold::Withheld(group) => holdout_groups.insert(*group),
                };
            }
            assert!(training_groups.is_disjoint(&holdout_groups));
            assert!(training_groups.len() >= 4 && holdout_groups.len() >= 2);
        }
    }

    #[test]
    fn observation_holdout_groups_exchange_clock_and_duplicate_exclusions() {
        let input = study(concat!(
            "transmission,t1,node1,node50,2026-01-01T11:59:59Z,p1,1,,,,\n",
            "reception,copy,node2,node50,2026-01-02T12:00:00Z,p2,1,-76,915,43.5,-78.45\n",
            "reception,edge,node1,node50,2026-01-02T01:00:00.0001+01:00,edge,1,-74,915,43.5,-78.45\n",
            "reception,relay,node3,node50,2026-01-10T12:00:00Z,p1,2,-74,915,43.5,-78.45\n"
        ));
        let cancel = CancellationToken::new();
        let split = Holdout::freeze(&input, 50, Question::Pairs, &cancel).unwrap();
        for i in [0, 14] {
            assert_eq!(split.receptions()[i], Err(Exclusion::AmbiguousExchange));
        }
        assert_eq!(split.transmissions()[0], Err(Exclusion::AmbiguousExchange));
        for i in [1, 12] {
            assert_eq!(split.receptions()[i], Err(Exclusion::DuplicateAttempt));
        }
        let days = Holdout::freeze(&input, 50, Question::LaterDays, &cancel).unwrap();
        assert_eq!(days.receptions()[13], Err(Exclusion::TimeUnknown));
        cancel.cancel();
        assert!(Holdout::freeze(&input, 50, Question::Sites, &cancel).is_err());
    }

    #[test]
    fn observation_holdout_groups_retry_cancel_concurrent_and_public_comparison() {
        use super::super::score::{CHANGE_FIRST_PASS, score_observations};
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let (_scratch, data, model) = super::super::score::tests::cached_data();
        let mut input = study("");
        input.model = model;
        input.data = Some(data.clone());
        let token = CancellationToken::new();
        let freeze = || Holdout::freeze(&input, 50, Question::Pairs, &token).unwrap();
        let variant = [ModelVariant::ReceiverMedian12Db];
        let cold = freeze();
        CHANGE_FIRST_PASS.set(true);
        let retry = prepare_fit(&input, &cold, &variant, &token);
        assert!(
            matches!(retry, Err(AnalysisError::InvalidInput(ref s)) if s.contains("after the split"))
        );
        assert_ne!(cold.data, Some(data.version()));
        assert!(!recording_spent(&input.records).unwrap());

        let split = freeze();
        let stop = CancellationToken::new();
        let waiting = prepare_fit(&input, &split, &variant, &stop).unwrap();
        assert!(prepare_fit(&input, &split, &variant, &token).is_err());
        assert!(score_observations(&input, &token).is_err());
        stop.cancel();
        assert!(waiting.accept(Some(data.version())).is_none());
        let stale = prepare_fit(&input, &split, &variant, &token).unwrap();
        data.population.update_sources(vec![]);
        assert!(stale.accept(Some(data.version())).is_none());
        assert!(!recording_spent(&input.records).unwrap());
        let split = freeze();
        let pending = prepare_comparison(&input, &token).unwrap();
        assert!(prepare_fit(&input, &split, &variant, &token).is_err());
        drop(pending);
        drop(prepare_fit(&input, &split, &variant, &token).unwrap());
        assert!(!recording_spent(&input.records).unwrap());
        let comparison = score_observations(&input, &token).unwrap();
        assert!(!comparison.groups.is_empty());
        assert!(recording_spent(&input.records).unwrap());
        assert!(validate_fit(&input, &split, &variant, &token).is_err());
        assert!(score_observations(&input, &token).is_ok());
    }

    #[test]
    fn observation_holdout_nlcd_publication_stales_queued_fit() {
        use crate::engine::disk_cache::{self, CacheCategory, CacheDirectories};

        // The managed disk inventory is process-global.
        const CHILD: &str = "RIDGECAST_OBSERVATION_NLCD_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .env(CHILD, "1")
                .args([
                    "--exact",
                    "analysis::observations::validation::tests::observation_holdout_nlcd_publication_stales_queued_fit",
                    "--nocapture",
                ])
                .output()
                .unwrap();
            assert!(
                child.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            );
            return;
        }

        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let (scratch, data, mut model) = super::super::score::tests::cached_data();
        model.land_cover.enabled = true;
        let land = &data.land;
        let fallback = land.cache_dir().join("worldcover_n43_w079.tif");
        crate::engine::landcover::write_test_crop(
            &mut std::fs::File::create(fallback).unwrap(),
            &vec![10; 3600 * 3600],
        );
        disk_cache::configure(
            CacheDirectories::from_roots(
                &scratch.path().join("maps"),
                data.terrain.cache_dir(),
                land.cache_dir(),
                &scratch.path().join("pop"),
                &scratch.path().join("lidar"),
            ),
            Default::default(),
        );
        let sample =
            || land.generate_class_profile_cached_worker(43.5, -78.5, 43.5, -78.45, 2, None, 0);
        assert_eq!(sample(), [43, 43]);

        let cancel = CancellationToken::new();
        let make_study = |extra| {
            let mut input = study(extra);
            input.model = model.clone();
            input.data = Some(data.clone());
            input
        };
        let input = make_study("");
        let displayed = make_study(
            "reception,historical,node1,node50,2026-01-01T13:00:00Z,other,1,-75,915,43.5,-78.45\n",
        );
        let freeze = |input| Holdout::freeze(input, 50, Question::Pairs, &cancel).unwrap();
        let variant = [ModelVariant::ReceiverMedian12Db];
        // Warm the terrain generation before freezing. WorldCover has already
        // been decoded from disk without writing to the managed cache.
        assert!(
            !score_unpublished(&input, &cancel)
                .unwrap()
                .groups
                .is_empty()
        );
        let shown = validate_fit(&displayed, &freeze(&displayed), &variant, &cancel).unwrap();
        assert!(shown.summary.fit.offset_db.is_some());
        let before = data.version();
        let pending = prepare_fit(&input, &freeze(&input), &variant, &cancel).unwrap();
        assert!(!recording_spent(&input.records).unwrap());

        // Finalize a genuinely different, higher-priority source, as the
        // downloader does after receipt validation and before decoding it.
        let nlcd = land.cache_dir().join("nlcd_n43_w079.tif");
        let staged = nlcd.with_extension("part");
        let mut tiff =
            tiff::encoder::TiffEncoder::new(std::fs::File::create(&staged).unwrap()).unwrap();
        tiff.new_image::<tiff::encoder::colortype::Gray8>(2, 2)
            .unwrap()
            .write_data(&[21; 4])
            .unwrap();
        drop(tiff);
        let content = disk_cache::content_revision(CacheCategory::LandCover);
        let crops = disk_cache::land_cover_crop_generation();
        std::fs::rename(staged, &nlcd).unwrap();
        disk_cache::note_file_written(&nlcd, std::fs::metadata(&nlcd).unwrap().len());
        assert_eq!(
            disk_cache::content_revision(CacheCategory::LandCover),
            content + 1
        );
        assert_eq!(disk_cache::land_cover_crop_generation(), crops);
        let after = data.version();
        assert!(
            pending.accept(Some(after)).is_none(),
            "queued fit used the fallback"
        );
        assert!(!recording_spent(&input.records).unwrap());
        assert_ne!(
            shown.data,
            Some(after),
            "displayed fit must become historical"
        );
        assert_ne!(before, after);

        // The first new fit decodes NLCD cold. Loading the same bytes again
        // must leave the content generation unchanged and preserve the result.
        let current = validate_fit(&input, &freeze(&input), &variant, &cancel).unwrap();
        assert!(current.summary.fit.offset_db.is_some());
        assert_eq!(sample(), [21, 21]);
        assert_eq!(current.data, Some(data.version()));
        assert_eq!(after, data.version());
    }

    #[test]
    fn observation_holdout_groups_offline_import_export_reopen_and_spent_guard() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let (_scratch, data, model) = super::super::score::tests::cached_data();
        let cancel = CancellationToken::new();
        let mut input = study(
            "reception,extreme,node1,node50,2026-01-01T13:00:00Z,out,1,1e300,915,43.5,-78.45\n",
        );
        input.data = Some(data);
        input.model = model;
        score_unpublished(&input, &cancel).unwrap();
        let freeze = |q| Holdout::freeze(&input, 50, q, &cancel).unwrap();
        let split = freeze(Question::Pairs);
        let variant = [ModelVariant::ReceiverMedian12Db];
        assert!(validate_fit(&input, &split, &[], &cancel).is_err());
        assert!(validate_fit(&input, &split, &[variant[0]; 2], &cancel).is_err());
        let report = validate_fit(&input, &split, &variant, &cancel).unwrap();
        assert_eq!(report.summary.fit.withheld_groups, 3);
        assert_eq!(report.summary.fit.training_groups, 9);
        assert!(matches!(report.rows[12], Err(Exclusion::InvalidPower)));
        assert!(report.summary.fit.improved());
        let original = report.preview_dbm(0, false);
        assert_ne!(original, report.preview_dbm(0, true));
        assert_eq!(original, report.preview_dbm(0, false));
        assert_eq!(report.preview_dbm(12, true), None);
        let mut bytes = report.encode(&cancel).unwrap();
        let json = std::str::from_utf8(&bytes).unwrap();
        assert!(!json.contains("node50") && !json.contains("-78.45"));
        assert!(validate_fit(&input, &freeze(Question::Sites), &variant, &cancel).is_err());
        exposure::simulate_restart(report.summary.source_sha256);
        let pending = ValidationReport::prepare_reopen(&bytes, &cancel).unwrap();
        assert!(prepare_fit(&input, &freeze(Question::Sites), &variant, &cancel).is_err());
        pending.discard();
        assert!(!recording_spent(&input.records).unwrap());
        let history = ValidationReport::reopen(&bytes, &cancel).unwrap();
        assert!(history.historical());
        assert_eq!(history.preview_dbm(0, true), original);
        assert_eq!(history.summary.split_sha256, split.digest());
        assert_eq!(history.summary.fit, report.summary.fit);
        assert!(validate_fit(&input, &freeze(Question::LaterDays), &variant, &cancel).is_err());
        bytes[5] ^= 1;
        assert!(ValidationReport::reopen(&bytes, &cancel).is_err());
        cancel.cancel();
        assert!(report.encode(&cancel).is_err());
    }

    #[test]
    fn observation_holdout_groups_archive_uses_canonical_hz() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let (_scratch, data, model) = super::super::score::tests::cached_data();
        let cancel = CancellationToken::new();
        let sample = study(
            "reception,mixed,node2,node50,2026-01-08T09:00:00Z,mixed,1,-75,915,43.5,-78.45\n",
        );
        let mut mesh = sample.network;
        mesh.frequency_mhz = 915.0000001;
        let mut explicit = mesh.get_node(1).unwrap().clone();
        explicit.radio.frequency_hz = Some(915_000_000);
        mesh.add_node(explicit);
        let mut input = MatchedStudy::new(sample.records, mesh, model, None, &cancel).unwrap();
        input.data = Some(data);
        score_unpublished(&input, &cancel).unwrap();
        let split = Holdout::freeze(&input, 50, Question::Pairs, &cancel).unwrap();
        let mut report =
            validate_fit(&input, &split, &[ModelVariant::ReceiverMedian12Db], &cancel).unwrap();
        let bytes = report.encode(&cancel).unwrap();
        let history = ValidationReport::reopen(&bytes, &cancel).unwrap();
        assert!(history.historical());
        assert_eq!(history.rows[0].as_ref().unwrap().frequency_mhz, 915.);
        assert_eq!(history.rows[1].as_ref().unwrap().frequency_mhz, 915.0000001);
        assert_eq!(history.summary.fit, report.summary.fit);
        report.rows[0].as_mut().unwrap().frequency_mhz = 915.000001;
        let altered = report.encode(&cancel).unwrap();
        assert!(ValidationReport::reopen(&altered, &cancel).is_err());
    }

    #[test]
    fn observation_holdout_groups_archive_rejects_rechecksummed_contradictions() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let (_scratch, data, model) = super::super::score::tests::cached_data();
        let cancel = CancellationToken::new();
        let mut input =
            study("reception,x,node1,node50,2026-01-08T09:00:00Z,new,1,-75,915,43.5,-78.45\n");
        input.data = Some(data);
        input.model = model;
        score_unpublished(&input, &cancel).unwrap();
        let check = |question, change: fn(&mut ValidationReport)| {
            let split = Holdout::freeze(&input, 50, question, &cancel).unwrap();
            let mut report =
                validate_fit(&input, &split, &[ModelVariant::ReceiverMedian12Db], &cancel).unwrap();
            let bytes = report.encode(&cancel).unwrap();
            assert!(
                ValidationReport::reopen(&bytes, &cancel)
                    .unwrap()
                    .historical()
            );
            exposure::simulate_restart(report.summary.source_sha256);
            change(&mut report);
            // Recompute the numeric summary AND file checksum. The contradiction
            // must be detected using the recorded group and direction.
            report.summary.fit = fit(&mut report.rows, &cancel).unwrap();
            let bytes = report.encode(&cancel).unwrap();
            assert!(ValidationReport::reopen(&bytes, &cancel).is_err());
            assert!(!recording_spent(&input.records).unwrap());
        };
        check(Question::Pairs, |r| r.summary.question = Question::Sites);
        check(Question::Pairs, |r| {
            r.rows[0].as_mut().unwrap().fold = Fold::Withheld(Group::Pair(50, 1))
        });
        check(Question::Pairs, |r| {
            r.rows[0].as_mut().unwrap().endpoints[0] = 50
        });
        check(Question::Pairs, |r| {
            r.rows[0].as_mut().unwrap().frequency_mhz = 917.
        });
        check(Question::Sites, |r| {
            r.rows[0].as_mut().unwrap().fold = Fold::Withheld(Group::Standalone(5))
        });
        check(Question::Sites, |r| {
            r.rows[0].as_mut().unwrap().fold = Fold::Withheld(Group::Site(500))
        });
        check(Question::LaterDays, |r| {
            r.rows[0].as_mut().unwrap().fold = Fold::Training(Group::UtcDay(99_999))
        });
    }

    #[test]
    fn observation_holdout_groups_unequal_clusters_and_insufficient_support() {
        let cancel = CancellationToken::new();
        let mut rows: Vec<Row> = (1..=6)
            .chain([5; 100])
            .map(|id| {
                let group = Group::Pair(id, 50);
                Ok(Prediction {
                    endpoints: [id, 50],
                    fold: if id > 4 {
                        Fold::Withheld(group)
                    } else {
                        Fold::Training(group)
                    },
                    frequency_mhz: 915.,
                    measured_dbm: if id == 6 { -73. } else { -60. },
                    baseline_dbm: -80.,
                    candidate_dbm: None,
                })
            })
            .collect();
        let insufficient = fit(&mut rows[..5], &cancel).unwrap();
        assert!(insufficient.errors.is_none() && !insufficient.improved());
        let result = fit(&mut rows, &cancel).unwrap();
        assert_eq!(result.offset_db, Some(12.));
        // 101 rows gain 12 dB in one cluster, one row gains 2 dB in the other.
        let errors = result.errors.unwrap();
        assert_eq!(errors.gain_db, 7.);
        assert_eq!(errors.cluster_standard_error_db, 5.);
        assert_eq!(errors.worst_group_gain_db, 2.);
    }

    #[test]
    fn observation_holdout_groups_training_alone_controls_fit_and_overfit_is_rejected() {
        let cancel = CancellationToken::new();
        for (truth, improved) in [(-74., true), (-85., false)] {
            let mut rows: Vec<Row> = (1..=6)
                .map(|id| {
                    let g = Group::Pair(id, 50);
                    Ok(Prediction {
                        endpoints: [id, 50],
                        fold: if id > 4 {
                            Fold::Withheld(g)
                        } else {
                            Fold::Training(g)
                        },
                        frequency_mhz: 915.,
                        measured_dbm: if id > 4 { truth } else { -74. },
                        baseline_dbm: -80.,
                        candidate_dbm: None,
                    })
                })
                .collect();
            let result = fit(&mut rows, &cancel).unwrap();
            assert_eq!(result.offset_db, Some(6.));
            assert_eq!(result.improved(), improved);
            let errors = result.errors.unwrap();
            assert_eq!(errors.cluster_standard_error_db, 0.);
            assert_eq!(errors.gain_db, if improved { 6. } else { -6. });
            rows[0].as_mut().unwrap().fold = Fold::Training(Group::Pair(5, 50));
            assert!(fit(&mut rows, &cancel).is_err());
        }
    }
}
