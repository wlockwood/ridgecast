//! Worker-only, single-listener offline evaluation. Unbound reports can describe
//! missing support but cannot supply an accuracy estimate. V1 compares synthetic
//! single-hop group messages only. It never infers a cause from a missing frame.
use super::{
    PreparedScenario, RunStatus, SimError, SimulationReport,
    profiles::{Firmware, RADIO, Role},
    receiver::RECEIVER_VERSION,
    report::Outcome,
    run,
};
use crate::analysis::{
    jobs::CancellationToken,
    observations::{
        ObservationSet, SourceFormat,
        matching::MatchedStudy,
        score::join_delivery,
        validation::{Exclusion, Fold, Group, Holdout, Question, publish_replay},
    },
};
use chrono::{DateTime, FixedOffset};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};

type Hash = [u8; 32];
type Membership = Result<Fold, Exclusion>;
const INVALID: SimError =
    SimError::InvalidInput("Replay provenance or predeclared schedule does not match");
const LEAK: SimError = SimError::InvalidInput("Overlapping calibration and evaluation identities");

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComparisonKey {
    pub firmware_revision: &'static str,
    pub radio_profile: Hash,
    pub receiver_model: &'static str,
    pub offered_messages: usize,
    pub load_window_us: u64,
    pub scenario: Hash,
    pub propagation: Hash,
    pub clock_origin: DateTime<FixedOffset>,
    pub site_split: Hash,
    pub date_split: Hash,
    pub site: Group,
    pub day: Group,
    pub grade: Grade,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grade {
    SyntheticExperimental,
}

#[derive(Debug)]
pub struct ValidationReport {
    pub version: u16,
    pub source: Hash,
    pub receiver: u32,
    pub split: Hash,
    pub comparison: Option<ComparisonKey>,
    pub opportunities: usize,
    pub paired: usize,
    pub omitted_transmissions: usize,
    pub omitted_receptions: usize,
    pub delivery_rate: Option<f64>,
    pub delivery_bounds: Option<(f64, f64)>,
    pub predicted_rate: Option<f64>,
    pub absolute_delivery_error: Option<f64>,
    pub deadline_misses: Option<usize>,
    pub latency_pairs: usize,
    pub latency_mae_us: Option<f64>,
    /// Neither cause labels nor probabilistic forecasts are present in v1.
    pub collision_rate: Option<f64>,
    pub brier: Option<f64>,
}

#[derive(Debug, PartialEq)]
pub(super) struct Binding {
    source: Source,
    key: ComparisonKey,
    forecast: Hash,
    // Source transmission index -> recipient index.
    rows: Vec<Option<usize>>,
    dates: Vec<Membership>,
}

#[derive(Debug)]
struct Source(Weak<ObservationSet>);

impl PartialEq for Source {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

fn check(cancel: &CancellationToken) -> Result<(), SimError> {
    cancel.check().map_err(|_| SimError::Canceled)
}

// A local report has public, editable fields. Seal just the inputs to scoring.
fn fingerprint(p: &SimulationReport) -> Result<Hash, SimError> {
    if p.recipients.len() > super::scenario::MAX_MESSAGES {
        return Err(INVALID);
    }
    let mut hash = Sha256::new();
    serde_json::to_writer(
        &mut hash,
        &(
            p.schema,
            p.scenario_digest,
            p.traffic_digest,
            p.propagation_digest,
            p.terrain,
            p.ruleset,
            p.seed,
            p.observation,
            p.observed_until_us,
            &p.recipients,
        ),
    )
    .map_err(|_| INVALID)?;
    Ok(hash.finalize().into())
}

fn validate_split(
    set: &ObservationSet,
    split: &Holdout,
    cancel: &CancellationToken,
) -> Result<(), SimError> {
    if !split.belongs_to(set)
        || split.transmissions().len() != set.transmissions.len()
        || split.receptions().len() != set.receptions.len()
        || set.monitoring_windows.len() > crate::analysis::observations::MAX_ROWS
    {
        return Err(INVALID);
    }
    for row in split.transmissions().iter().chain(split.receptions()) {
        check(cancel)?;
        if *row == Err(Exclusion::AmbiguousExchange) {
            return Err(LEAK);
        }
    }
    Ok(())
}

/// Owner-supplied manifest label certifying the independent application
/// schedule, endpoint roles, channel and modem. Never infer it from receptions.
pub fn schedule_label(
    inputs: &PreparedScenario,
    origin: DateTime<FixedOffset>,
    propagation: Hash,
) -> String {
    use std::fmt::Write;
    let mut label = format!("synthetic-group-v1/{origin}/");
    for byte in inputs.digest().into_iter().chain(propagation) {
        let _ = write!(label, "{byte:02x}");
    }
    label
}

/// Run only the frozen application schedule. Never insert recorded on-air
/// events here. A recording must explicitly certify the schedule and clocks.
/// Bind after reviewing D2 station matches, before inspecting receiver outcomes.
pub fn predict_replay(
    study: &MatchedStudy,
    sites: &Holdout,
    inputs: &PreparedScenario,
    origin: DateTime<FixedOffset>,
    cancel: &CancellationToken,
) -> Result<SimulationReport, SimError> {
    let set = &study.records;
    validate_split(set, sites, cancel)?;
    let receiver = sites.receiver();
    let freeze = |question| {
        Holdout::freeze(study, receiver, question, cancel).map_err(|_| {
            if cancel.is_canceled() {
                SimError::Canceled
            } else {
                INVALID
            }
        })
    };
    if sites.question() != Question::Sites || sites.digest() != freeze(Question::Sites)?.digest() {
        return Err(INVALID);
    }
    let days = freeze(Question::LaterDays)?;
    validate_split(set, &days, cancel)?;
    let s = inputs.scenario();
    let meta = &set.manifest.metadata;
    let rx = inputs
        .radios()
        .endpoint(u64::from(receiver))
        .ok_or(INVALID)?;
    let radio = rx.radio.ok_or(INVALID)?;
    if set.manifest.format != SourceFormat::CsvV1
        || meta.rights.as_deref().is_none_or(|r| r.trim().is_empty())
        || meta.sampling.as_deref() != Some("synthetic-single-attempt-v1")
        || meta.clock_error_ms != Some(0.)
        || meta.hardware.as_deref() != Some(RECEIVER_VERSION)
        || meta.firmware_revision.as_deref() != Some(rx.firmware.revision())
        || rx.firmware != Firmware::MeshCore118
        || s.ruleset != 1
        || s.observation.start_us != 0
        || s.traffic.is_empty()
        || s.endpoints.iter().any(|e| {
            e.role != Role::Companion || e.radio != Some(radio) || !e.initial_seen.is_empty()
        })
    {
        return Err(INVALID);
    }
    let mut messages = BTreeMap::new();
    for m in &s.traffic {
        check(cancel)?;
        if m.recipients != [rx.id]
            || m.deadline_us >= s.observation.end_us + s.observation.drain_us
            || m.deadline_us - m.at_us > 2_000_000
        {
            return Err(INVALID);
        }
        messages.insert(m.id.to_string(), (m, None));
    }
    let mut rows = vec![None; set.transmissions.len()];
    let mut group = None;
    let mut has_training = false;
    let channel = radio.channel.to_string();
    for (i, tx) in set.transmissions.iter().enumerate() {
        check(cancel)?;
        let folds = (sites.transmissions()[i], days.transmissions()[i]);
        let intended = study.node_id(&tx.receiver) == Some(receiver);
        has_training |= intended
            && matches!(
                folds,
                (Ok(Fold::Training(Group::Site(_))), Ok(Fold::Training(_)))
            );
        let event = &tx.event;
        let message = event.packet_id.as_ref().and_then(|id| messages.get_mut(id));
        let (Ok(Fold::Withheld(site @ Group::Site(_))), Ok(Fold::Withheld(day))) = folds else {
            if message.is_some() {
                return Err(LEAK);
            }
            continue;
        };
        let (m, sent) = message.ok_or(INVALID)?;
        if !intended || sent.replace(i).is_some() {
            return Err(INVALID);
        }
        let at = event
            .at
            .ok_or(INVALID)?
            .signed_duration_since(origin)
            .num_nanoseconds()
            .ok_or(INVALID)?;
        if group
            .replace((site, day))
            .is_some_and(|pair| pair != (site, day))
            || study.node_id(&tx.sender).map(u64::from) != Some(m.source)
            || event.channel.as_deref() != Some(&channel)
            || event.attempt_id.as_deref() != Some("1")
            || event.relayed == Some(true)
            || event
                .original_sender
                .as_ref()
                .is_some_and(|o| o != &tx.sender)
            || at < (m.at_us * 1000) as i64
            || at >= (s.observation.end_us * 1000) as i64
        {
            return Err(INVALID);
        }
        rows[i] = Some(m.id);
    }
    let (site, day) = group.ok_or(INVALID)?;
    if !has_training || messages.values().any(|(_, sent)| sent.is_none()) {
        return Err(INVALID);
    }
    // A conflicting report of the same packet (for example, another attempt
    // or frequency) must not turn into a miss on the predeclared channel.
    // D3 can ignore events outside its search horizon. Our tighter v1
    // contract allows only one send and one receipt per identity, so every
    // receipt of that identity must belong to that send.
    let mut received = vec![false; set.transmissions.len()];
    for rx in &set.receptions {
        check(cancel)?;
        let Some((_, Some(i))) = rx.event.packet_id.as_ref().and_then(|id| messages.get(id)) else {
            continue;
        };
        let tx = &set.transmissions[*i];
        let at = rx.event.at.ok_or(INVALID)?;
        let elapsed = at.signed_duration_since(tx.event.at.ok_or(INVALID)?);
        if std::mem::replace(&mut received[*i], true)
            || !(chrono::TimeDelta::zero()..=chrono::TimeDelta::seconds(2)).contains(&elapsed)
            || at.signed_duration_since(origin)
                >= chrono::TimeDelta::microseconds(
                    (s.observation.end_us + s.observation.drain_us) as i64,
                )
            || rx.sender.as_ref() != Some(&tx.sender)
            || rx.receiver != tx.receiver
            || rx.event.attempt_id != tx.event.attempt_id
            || rx.event.channel != tx.event.channel
            || rx
                .measurement
                .frequency_mhz
                .is_some_and(|mhz| mhz != f64::from(RADIO.frequency_hz) / 1e6)
            || rx
                .measurement
                .bandwidth_hz
                .is_some_and(|hz| hz != f64::from(RADIO.bandwidth_hz))
        {
            return Err(INVALID);
        }
    }
    let mut report = run(inputs, cancel)?;
    if report.status != RunStatus::Reached || report.has_unknown {
        check(cancel)?;
        return Err(INVALID);
    }
    let propagation = report.propagation_digest.ok_or(INVALID)?;
    if meta.radio_settings.as_deref() != Some(&schedule_label(inputs, origin, propagation)) {
        return Err(INVALID);
    }
    let key = ComparisonKey {
        firmware_revision: rx.firmware.revision(),
        radio_profile: RADIO.digest(),
        receiver_model: RECEIVER_VERSION,
        offered_messages: s.traffic.len(),
        load_window_us: s.observation.end_us,
        scenario: inputs.digest(),
        propagation,
        clock_origin: origin,
        site_split: sites.digest(),
        date_split: days.digest(),
        site,
        day,
        grade: Grade::SyntheticExperimental,
    };
    let rows = rows
        .into_iter()
        .map(|id| {
            id.map(|id| {
                report
                    .recipients
                    .binary_search_by_key(&id, |r| r.message)
                    .map_err(|_| INVALID)
            })
            .transpose()
        })
        .collect::<Result<_, _>>()?;
    report.replay = Some(Arc::new(Binding {
        source: Source(Arc::downgrade(set)),
        key,
        forecast: fingerprint(&report)?,
        rows,
        dates: days.receptions().to_vec(),
    }));
    Ok(report)
}

pub fn score_replay(
    observed: &ObservationSet,
    predicted: &SimulationReport,
    split: &Holdout,
) -> Result<ValidationReport, SimError> {
    score_replay_with_cancel(observed, predicted, split, &CancellationToken::new())
}

pub fn score_replay_with_cancel(
    observed: &ObservationSet,
    predicted: &SimulationReport,
    split: &Holdout,
    cancel: &CancellationToken,
) -> Result<ValidationReport, SimError> {
    check(cancel)?;
    validate_split(observed, split, cancel)?;
    let mut report = ValidationReport {
        version: 1,
        source: observed.manifest.sha256,
        receiver: split.receiver(),
        split: split.digest(),
        comparison: None,
        opportunities: 0,
        paired: 0,
        omitted_transmissions: observed.transmissions.len(),
        omitted_receptions: observed.receptions.len(),
        delivery_rate: None,
        delivery_bounds: None,
        predicted_rate: None,
        absolute_delivery_error: None,
        deadline_misses: None,
        latency_pairs: 0,
        latency_mae_us: None,
        collision_rate: None,
        brier: None,
    };
    let Some(binding) = &predicted.replay else {
        return Ok(report);
    };
    let key = &binding.key;
    if !std::ptr::eq(binding.source.0.as_ptr(), observed)
        || predicted.status != RunStatus::Reached
        || predicted.has_unknown
        || predicted.first_unknown_us.is_some()
        || key.site_split != split.digest()
        || binding.forecast != fingerprint(predicted)?
        || binding.rows.len() != observed.transmissions.len()
        || binding.dates.len() != observed.receptions.len()
    {
        return Err(INVALID);
    }
    report.comparison = Some(key.clone());
    report.opportunities = key.offered_messages;
    let delivery = join_delivery(observed, cancel).map_err(|_| SimError::Canceled)?;
    let (mut hits, mut predictions, mut latency) = (0usize, 0usize, 0f64);
    for (i, &recipient) in binding.rows.iter().enumerate() {
        check(cancel)?;
        let Some(index) = recipient else { continue };
        let r = &predicted.recipients[index];
        let Ok(outcome) = delivery.attempts[i] else {
            continue;
        };
        let arrival = if let Some(j) = outcome {
            if split.receptions()[j] != Ok(Fold::Withheld(key.site))
                || binding.dates[j] != Ok(Fold::Withheld(key.day))
            {
                return Err(LEAK);
            }
            let rx = &observed.receptions[j];
            if rx.conflicted
                || rx.event.relayed == Some(true)
                || rx
                    .event
                    .original_sender
                    .as_ref()
                    .is_some_and(|s| s != &observed.transmissions[i].sender)
            {
                continue;
            }
            let nanos = rx
                .event
                .at
                .ok_or(INVALID)?
                .signed_duration_since(key.clock_origin)
                .num_nanoseconds()
                .ok_or(INVALID)?;
            report.omitted_receptions -= 1;
            Some(nanos as u64)
        } else {
            None
        };
        hits += usize::from(arrival.is_some_and(|ns| ns <= r.deadline_us * 1000));
        predictions += usize::from(r.delivery == Outcome::Timely);
        if let (Some(ns), Some(at)) = (arrival, r.delivered_us) {
            report.latency_pairs += 1;
            latency += ns.abs_diff(at * 1000) as f64 / 1000.;
        }
        report.paired += 1;
        report.omitted_transmissions -= 1;
    }
    let n = report.opportunities;
    report.delivery_bounds = Some((
        hits as f64 / n as f64,
        (hits + n - report.paired) as f64 / n as f64,
    ));
    if report.paired == 0 {
        return Ok(report);
    }
    let count = report.paired as f64;
    report.delivery_rate = Some(hits as f64 / count);
    report.predicted_rate = Some(predictions as f64 / count);
    report.absolute_delivery_error = Some(hits.abs_diff(predictions) as f64 / count);
    report.deadline_misses = Some(report.paired - hits);
    if report.latency_pairs > 0 {
        report.latency_mae_us = Some(latency / report.latency_pairs as f64);
    }
    publish_replay(observed, report, cancel).map_err(|_| {
        if cancel.is_canceled() {
            SimError::Canceled
        } else {
            SimError::InvalidInput("Replay requires a fresh recording")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        analysis::{
            jobs::CancellationToken,
            observations::{
                ImportRequest, import_observations,
                matching::MatchedStudy,
                validation::{Holdout, Question, prepare_comparison, recording_spent},
            },
        },
        graph::{models::NodeProfile, routing::MeshNetwork},
        simulation::{PowerEvidence, medium::ReferencePath, prepare, profiles::tests::mixed, run},
    };

    fn study(rows: &str) -> MatchedStudy {
        let text =
            format!("event,event_id,sender,receiver,channel,packet_id,attempt_id,time,end\n{rows}");
        let mut request = ImportRequest::csv(text.as_bytes());
        request.metadata.clock_error_ms = Some(0.);
        imported(request)
    }

    fn imported(request: ImportRequest<'_>) -> MatchedStudy {
        let cancel = CancellationToken::new();
        let mut mesh = MeshNetwork::new();
        mesh.frequency_mhz = 915.;
        for id in 1..=3 {
            let mut radio = NodeProfile {
                id,
                ..Default::default()
            };
            radio
                .attributes
                .insert("field_id".into(), format!("node{id}"));
            radio.radio.site = Some(id);
            mesh.add_node(radio);
        }
        let set = import_observations(&request, &cancel).unwrap().set;
        MatchedStudy::new(set.into(), mesh, Default::default(), None, &cancel).unwrap()
    }

    fn group() -> PreparedScenario {
        let mut s = mixed();
        s.seed = 3;
        s.endpoints.retain(|n| matches!(n.id, 1 | 3));
        s.observation.end_us = 4_000_000;
        s.traffic = (0..3)
            .map(|i| {
                let mut m = s.traffic[0].clone();
                m.id += i;
                m.at_us += i * 1_000_000;
                m.deadline_us += i * 1_000_000;
                m
            })
            .collect();
        prepare(s)
            .unwrap()
            .with_reference_paths(vec![
                ReferencePath::new(1, 3, 300., PowerEvidence::Known(-100.)),
                ReferencePath::new(3, 1, 300., PowerEvidence::Known(-100.)),
            ])
            .unwrap()
    }

    #[test]
    fn simulation_validation_leakage() {
        let cancel = CancellationToken::new();
        let inputs = group();
        let report = run(&inputs, &cancel).unwrap();
        let received = "reception,r,node1,node3,1,7,1,2026-01-02T12:00:00.100Z,\n";
        let rx = study(received);
        let split = Holdout::freeze(&rx, 3, Question::Sites, &cancel).unwrap();
        let receive_only = score_replay(&rx.records, &report, &split).unwrap();
        let leaked = study(&format!(
            "{received}transmission,t,node2,node3,1,7,1,2026-01-01T12:00:00Z,\n"
        ));
        let both = Holdout::freeze(&leaked, 3, Question::Sites, &cancel).unwrap();
        let leaked_split = score_replay(&leaked.records, &report, &both);
        assert!(leaked_split.is_err() && receive_only.delivery_rate.is_none());
        assert!(receive_only.collision_rate.is_none());
        assert!(score_replay(&rx.records, &report, &both).is_err());
    }

    const GROUP: &str = include_str!("fixtures/validation/group.csv");

    fn reviewed<'a>(
        csv: &'a str,
        inputs: &PreparedScenario,
        origin: DateTime<FixedOffset>,
    ) -> ImportRequest<'a> {
        let mut req = ImportRequest::csv(csv.as_bytes());
        req.metadata.clock_error_ms = Some(0.);
        req.metadata.rights = Some("Synthetic test".into());
        req.metadata.hardware = Some(RECEIVER_VERSION.into());
        req.metadata.firmware_revision = Some(Firmware::MeshCore118.revision().into());
        let cancel = CancellationToken::new();
        let medium = crate::simulation::build_medium(&inputs.radios(), &cancel).unwrap();
        let propagation = crate::simulation::report::propagation_digest(&medium, &cancel).unwrap();
        req.metadata.radio_settings = Some(schedule_label(inputs, origin, propagation));
        req.metadata.sampling = Some("synthetic-single-attempt-v1".into());
        req
    }

    #[test]
    fn simulation_validation_leakage_withheld_only() {
        let cancel = CancellationToken::new();
        let inputs = group();
        let origin = "2026-01-02T12:00:00Z".parse().unwrap();
        let study = imported(reviewed(GROUP, &inputs, origin));
        let split = Holdout::freeze(&study, 3, Question::Sites, &cancel).unwrap();
        let days = Holdout::freeze(&study, 3, Question::LaterDays, &cancel).unwrap();
        for folds in [&split, &days] {
            assert!(matches!(folds.transmissions()[1], Ok(Fold::Training(_))));
            assert!(matches!(folds.receptions()[0], Ok(Fold::Training(_))));
            assert!(matches!(folds.receptions()[1], Ok(Fold::Withheld(_))));
        }
        let forecast = predict_replay(&study, &split, &inputs, origin, &cancel).unwrap();
        let mut tampered = forecast.clone();
        tampered.recipients[0].delivered_us = None;
        assert!(score_replay(&study.records, &tampered, &split).is_err());
        assert!(score_replay(&study.records, &forecast, &days).is_err());
        let copy = imported(reviewed(GROUP, &inputs, origin));
        let other = Holdout::freeze(&copy, 3, Question::Sites, &cancel).unwrap();
        assert!(score_replay(&copy.records, &forecast, &other).is_err());
        let result = score_replay(&study.records, &forecast, &split).unwrap();
        assert_eq!(
            (
                result.opportunities,
                result.paired,
                result.omitted_transmissions,
                result.omitted_receptions
            ),
            (3, 2, 2, 1)
        );
        assert_eq!(result.delivery_rate, Some(0.5));
        assert_eq!(result.delivery_bounds, Some((1. / 3., 2. / 3.)));
        assert_eq!(result.predicted_rate, Some(1.));
        assert_eq!(result.absolute_delivery_error, Some(0.5));
        assert_eq!(result.deadline_misses, Some(1));
        assert_eq!(result.latency_pairs, 1);
        assert_eq!(result.latency_mae_us, Some(42_399.));
        assert!(result.brier.is_none() && result.collision_rate.is_none());
        let key = result.comparison.unwrap();
        assert_eq!(key.grade, Grade::SyntheticExperimental);
        assert_eq!(key.site, Group::Site(1));
        assert_eq!(key.date_split, days.digest());
        assert_eq!(key.site_split, split.digest());
        assert!(score_replay(&study.records, &forecast, &split).is_err());
    }

    #[test]
    fn simulation_validation_delivery_comparison_spends_replay_evidence() {
        let cancel = CancellationToken::new();
        let inputs = group();
        let origin = "2026-01-02T12:00:00Z".parse().unwrap();
        let csv = GROUP.replace("reception,r7,", "reception,delivery-exposed,");
        let study = imported(reviewed(&csv, &inputs, origin));
        let split = Holdout::freeze(&study, 3, Question::Sites, &cancel).unwrap();
        let forecast = predict_replay(&study, &split, &inputs, origin, &cancel).unwrap();

        let report = prepare_comparison(&study, &cancel)
            .unwrap()
            .accept(None)
            .unwrap();
        assert!(report.groups.is_empty());
        assert_eq!(report.delivery.eligible, 2);
        assert_eq!(report.delivery.rate(), Some(0.5));
        assert!(
            !recording_spent(&study.records).unwrap(),
            "RSSI is still fresh"
        );
        assert!(
            score_replay(&study.records, &forecast, &split).is_err(),
            "the accepted delivery outcomes were already inspected"
        );
        let reopened = imported(reviewed(&csv, &inputs, origin));
        let split = Holdout::freeze(&reopened, 3, Question::Sites, &cancel).unwrap();
        let forecast = predict_replay(&reopened, &split, &inputs, origin, &cancel).unwrap();
        assert!(score_replay(&reopened.records, &forecast, &split).is_err());
    }

    #[test]
    fn simulation_validation_discarded_delivery_comparisons_preserve_replay_evidence() {
        let cancel = CancellationToken::new();
        let inputs = group();
        let origin = "2026-01-02T12:00:00Z".parse().unwrap();
        let csv = GROUP.replace("reception,r7,", "reception,delivery-withheld,");
        let study = imported(reviewed(&csv, &inputs, origin));
        let split = Holdout::freeze(&study, 3, Question::Sites, &cancel).unwrap();
        let forecast = predict_replay(&study, &split, &inputs, origin, &cancel).unwrap();

        let pending = prepare_comparison(&study, &cancel).unwrap();
        assert!(
            score_replay(&study.records, &forecast, &split).is_err(),
            "a pending comparison has reserved the same delivery evidence"
        );
        pending.discard();

        let canceled = CancellationToken::new();
        let pending = prepare_comparison(&study, &canceled).unwrap();
        canceled.cancel();
        assert!(pending.accept(None).is_none());

        let result = score_replay(&study.records, &forecast, &split).unwrap();
        assert_eq!(result.delivery_rate, Some(0.5));
        assert!(recording_spent(&study.records).unwrap());
        assert!(score_replay(&study.records, &forecast, &split).is_err());
    }

    #[test]
    fn simulation_validation_leakage_unmonitored() {
        let cancel = CancellationToken::new();
        let inputs = group();
        let origin = "2026-01-02T12:00:00Z".parse().unwrap();
        let csv = GROUP.split_once("monitoring,").unwrap().0;
        let study = imported(reviewed(csv, &inputs, origin));
        let split = Holdout::freeze(&study, 3, Question::Sites, &cancel).unwrap();
        let altered = inputs
            .clone()
            .with_reference_paths(vec![
                ReferencePath::new(1, 3, 300., PowerEvidence::Known(-140.)),
                ReferencePath::new(3, 1, 300., PowerEvidence::Known(-100.)),
            ])
            .unwrap();
        assert!(predict_replay(&study, &split, &altered, origin, &cancel).is_err());
        let report = predict_replay(&study, &split, &inputs, origin, &cancel).unwrap();
        let result = score_replay(&study.records, &report, &split).unwrap();
        assert_eq!(result.delivery_bounds, Some((0., 1.)));
        assert!(result.delivery_rate.is_none() && result.deadline_misses.is_none());
        cancel.cancel();
        assert!(matches!(
            score_replay_with_cancel(&study.records, &report, &split, &cancel),
            Err(SimError::Canceled)
        ));
    }

    #[test]
    fn simulation_validation_leakage_impossible_reception() {
        let cancel = CancellationToken::new();
        let inputs = group();
        let origin = "2026-01-02T12:00:00Z".parse().unwrap();
        for csv in [
            GROUP.replace("02T12:00:00.100Z", "02T12:00:00.000Z"),
            GROUP.replace("02T12:00:00.100Z", "02T12:00:02.001000001Z"),
            format!(
                "{}\nreception,copy,node1,node3,1,7,1,2026-01-02T12:00:00.101Z,\n",
                GROUP.trim_end()
            ),
            format!(
                "{}\nreception,copy,node1,node3,1,7,1,2026-01-02T12:00:03.000Z,\n",
                GROUP.trim_end()
            ),
        ] {
            let study = imported(reviewed(&csv, &inputs, origin));
            let split = Holdout::freeze(&study, 3, Question::Sites, &cancel).unwrap();
            assert!(predict_replay(&study, &split, &inputs, origin, &cancel).is_err());
        }
    }

    #[test]
    fn simulation_validation_leakage_incompatible() {
        let cancel = CancellationToken::new();
        let inputs = group();
        let origin = "2026-01-02T12:00:00Z".parse().unwrap();
        let run = |req: ImportRequest<'_>| {
            let study = imported(req);
            let split = Holdout::freeze(&study, 3, Question::Sites, &cancel).unwrap();
            predict_replay(&study, &split, &inputs, origin, &cancel)
        };
        let mut req = reviewed(GROUP, &inputs, origin);
        req.metadata.clock_error_ms = None;
        assert!(run(req).is_err());
        let mut req = reviewed(GROUP, &inputs, origin);
        req.metadata.firmware_revision = None;
        assert!(run(req).is_err());
        let mut req = reviewed(GROUP, &inputs, origin);
        req.metadata.radio_settings = Some("another scenario".into());
        assert!(run(req).is_err());
        for csv in [
            GROUP.replace("node3,1,7", "node3,2,7"),
            GROUP.replace("r7,node1,node3,1,7,1", "r7,node1,node3,1,7,2"),
            GROUP.replace("node3,1,6", "node3,1,7"),
            GROUP.replace("12:00:01.001Z", "12:00:00.901Z"),
        ] {
            assert!(run(reviewed(&csv, &inputs, origin)).is_err());
        }
    }

    #[test]
    fn simulation_validation_source_and_quarantine() {
        use crate::simulation::profiles::TEST_REGRESSED;
        let frozen = prepare(mixed()).unwrap();
        let saved = serde_json::to_vec(frozen.scenario()).unwrap();
        let prior = TEST_REGRESSED.replace(&[Firmware::MeshCore118]);
        let historical = prepare(serde_json::from_slice(&saved).unwrap()).unwrap();
        assert_eq!(frozen.digest(), historical.digest());
        for node in historical.radios().endpoints() {
            let status = node.capabilities();
            assert!(status.specified && !status.field_evaluated);
            assert_eq!(
                status.fixture_verified,
                node.firmware != Firmware::MeshCore118
            );
        }
        let rejected = run(&historical, &CancellationToken::new());
        TEST_REGRESSED.set(prior);
        assert!(matches!(
            rejected,
            Err(SimError::InvalidEndpoint(1, "Unverified protocol policy"))
        ));
    }

    #[test]
    fn simulation_validation_receiver_schedule_only() {
        use crate::simulation::{Receiver, Reception, receiver::collisions::*};
        for (rx, power, offset, want) in [
            (R, -100., 0, vec![]),
            (Q, -100., 0, vec![A]),
            (R, -100., FRAME, vec![A, B]),
            (R, -90., 30_000, vec![]),
        ] {
            let mut receiver = Receiver::listening(rx).unwrap();
            let frames = [frame(A, 0), frame(B, offset)];
            let decodes: Vec<_> = trace(&channel(power), rx, &frames)
                .iter()
                .flat_map(|slice| receiver.advance(slice))
                .filter(|event| event.outcome == Reception::Decoded)
                .map(|event| event.tx)
                .collect();
            assert_eq!(decodes, want);
        }
    }

    fn experiment(input: crate::simulation::ScenarioV1, links: &[(u64, u64)]) -> SimulationReport {
        let mut paths = vec![];
        for tx in &input.endpoints {
            for rx in &input.endpoints {
                if tx.id != rx.id {
                    let dbm = if links.contains(&(tx.id, rx.id)) {
                        -100.
                    } else {
                        -140.
                    };
                    paths.push(ReferencePath::new(
                        tx.id,
                        rx.id,
                        300.,
                        PowerEvidence::Known(dbm),
                    ));
                }
            }
        }
        let input = prepare(input).unwrap().with_reference_paths(paths).unwrap();
        let report = run(&input, &CancellationToken::new()).unwrap();
        assert_eq!(report.status, RunStatus::Reached);
        assert!(!report.has_unknown && !report.trace_truncated);
        report
    }

    #[test]
    fn simulation_validation_terrain_pair() {
        use crate::{
            engine::download_tracker::with_cached_downloads_only,
            headless::{engine::TestEngine, link::LinkEvaluationSettings},
            link_solve::LinkSolve,
            simulation::{build_medium, run_with_snapshot},
        };
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        let input = group();
        let trial = |ridge: f32| {
            with_cached_downloads_only(|| {
                let engine = TestEngine::new();
                let path = engine
                    .terrain()
                    .cache_dir()
                    .join("glo30/Copernicus_DSM_COG_10_N00_00_E000_00_DEM.tif");
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                let mut grid = vec![100.; 101 * 101];
                grid[50 * 101..51 * 101].fill(ridge);
                TiffEncoder::new(std::fs::File::create(path).unwrap())
                    .unwrap()
                    .new_image::<Gray32Float>(101, 101)
                    .unwrap()
                    .write_data(&grid)
                    .unwrap();
                let mut config = engine.terrain().config();
                config.enable_glo30 = true;
                config.enable_3dep = false;
                config.enable_3dep_s3_mirror = false;
                config.enable_legacy_skadi_fallback = false;
                engine.terrain().update_config(config);
                let mut settings = LinkEvaluationSettings::snapshot(&engine);
                settings.land_cover.enabled = false;
                settings.propagation.itm_dsm.land_cover_blobs = false;
                let solve = LinkSolve {
                    nodes: [(1, 0.47), (3, 0.53)]
                        .into_iter()
                        .map(|(id, lat)| {
                            NodeProfile {
                                id,
                                lat,
                                lon: 0.5,
                                ..Default::default()
                            }
                            .resolve(None)
                        })
                        .collect(),
                    frequency_mhz: 915.,
                    propagation: settings.propagation,
                    land_cover_config: settings.land_cover,
                    terrain: engine.terrain().clone(),
                    land_cover: engine.land_cover().clone(),
                    population: engine.population().clone(),
                    cache: None,
                    target: None,
                    snr_marginal_db: 0.,
                    ambient_noise: Default::default(),
                    lidar_storage: Default::default(),
                    population_data_revision: 0,
                    propagation_status: String::new(),
                    cancel: None,
                    saved_links: None,
                };
                let snapshot = input.radios().with_link_solve(&solve);
                let cancel = CancellationToken::new();
                // The first tile load can advance the cache generation. In
                // that case discard the partial solve and start a fresh one.
                let medium = match build_medium(&snapshot, &cancel) {
                    Err(SimError::Canceled) if !cancel.is_canceled() => {
                        build_medium(&snapshot, &cancel).unwrap()
                    }
                    result => result.unwrap(),
                };
                let loss = medium.path(1, 3).unwrap().terrain.as_ref().unwrap().loss_db;
                let report = run_with_snapshot(&input, snapshot, None, &cancel).unwrap();
                assert_eq!(report.status, RunStatus::Reached);
                assert!(report.terrain && !report.has_unknown);
                (loss, report)
            })
        };
        let (flat_loss, flat) = trial(100.);
        let (ridge_loss, ridge) = trial(600.);
        assert_eq!((flat.summary.timely, ridge.summary.timely), (3, 0));
        assert!(ridge_loss > flat_loss);
        assert_eq!(ridge.traffic_digest, flat.traffic_digest);
        assert_ne!(ridge.propagation_digest, flat.propagation_digest);
    }

    // The hidden-sender fixture has deterministic isolated links. Apply
    // protocol compatibility before feeding those links to Packet Delivery.
    // All radios remain in the event model, including incompatible emitters.
    fn matched_controls(
        input: &crate::simulation::ScenarioV1,
        links: &[(u64, u64)],
    ) -> SimulationReport {
        use crate::analysis::{
            fixtures::{SnapshotBuilder, any_link},
            packet_delivery::compute_node_reachability_with_terminal,
        };
        let report = experiment(input.clone(), links);
        let nodes = &input.endpoints;
        let forwards = |i: usize| matches!(nodes[i].role, Role::SimpleRepeater | Role::Router);
        let connected = |a: usize, b: usize| {
            let (tx, rx) = (&nodes[a], &nodes[b]);
            tx.firmware == rx.firmware
                && tx.radio.unwrap().channel == rx.radio.unwrap().channel
                && links.contains(&(tx.id, rx.id))
        };
        let mut builder = SnapshotBuilder::with_nodes(nodes.len());
        for a in 0..nodes.len() {
            if forwards(a) {
                builder = builder.backbone(a as u16);
            }
            for b in 0..nodes.len() {
                if connected(a, b) {
                    builder = builder.directed(a as u16, b as u16, 15.);
                }
            }
        }
        let snapshot = builder.build();
        let index = |id| nodes.iter().position(|n| n.id == id).unwrap();
        assert_eq!(report.recipients.len(), input.traffic.len());
        for message in &input.traffic {
            let [target] = message.recipients[..] else {
                panic!("single target fixture")
            };
            let (a, b) = (index(message.source), index(target));
            let recipient = report
                .recipients
                .iter()
                .find(|r| r.message == message.id)
                .unwrap();
            assert_eq!(
                (
                    recipient.source,
                    recipient.recipient,
                    recipient.created_us,
                    recipient.deadline_us
                ),
                (message.source, target, message.at_us, message.deadline_us)
            );
            let graph = compute_node_reachability_with_terminal(
                &snapshot,
                &any_link(),
                &Default::default(),
                Some(a as u32),
                Some(b as u32),
                &[],
                &CancellationToken::new(),
            )
            .unwrap();
            let row = graph
                .node_rows
                .iter()
                .find(|r| r.node_id == b as u32)
                .unwrap();
            let two_hops = connected(a, b)
                || (0..nodes.len())
                    .any(|relay| forwards(relay) && connected(a, relay) && connected(relay, b));
            let expected = match (message.source, target) {
                (1, 3) if links.contains(&(2, 3)) => Some(2),
                (1, 3) => None,
                (4, 5) => Some(1),
                _ => panic!("unexpected control pair"),
            };
            assert!(row.exact_reachability);
            assert_eq!(row.best_hop_count, expected);
            assert_eq!(row.total_rx_prob, if expected.is_some() { 1. } else { 0. });
            assert_eq!(two_hops, expected.is_some());
        }
        report
    }

    #[test]
    fn simulation_validation_controls() {
        use crate::{
            analysis::packet_delivery::combine_point_direct,
            simulation::{
                profiles::PacketClass,
                protocol::Op,
                scenario::{CompanionRetry, DirectSettings},
                trace::Decision,
            },
        };
        let route = [0.9; 3];
        let reachable = |limit| {
            combine_point_direct(
                if route.len() <= limit {
                    route.iter().product()
                } else {
                    0.
                },
                Some(0.2),
            )
        };
        assert!((reachable(usize::MAX) - 0.7832).abs() < 1e-12);
        assert!((reachable(2) - 0.2).abs() < 1e-12);

        let mut s = mixed();
        s.seed = 3;
        let links = [(1, 2), (2, 3), (4, 2), (4, 5)];
        let loaded = matched_controls(&s, &links);
        s.traffic.truncate(1);
        let quiet = matched_controls(&s, &links);
        assert_eq!(quiet.recipients[0].delivered_us, Some(187_202));
        assert_eq!(quiet.nodes[1].airtime_us, Some(56_576));
        assert_eq!(loaded.recipients[0].delivery, Outcome::Missed);
        assert_eq!(loaded.nodes[1].airtime_us, Some(0));
        assert_eq!(loaded.recipients[1].delivery, Outcome::Timely);
        let actions: Vec<_> = quiet
            .trace
            .iter()
            .filter_map(|r| match r.decision {
                Decision::Policy(Op::Queue(t)) => Some((r.actor, r.rule, t.delay_us)),
                Decision::Policy(Op::Deliver) => Some((r.actor, r.rule, 0)),
                _ => None,
            })
            .collect();
        assert_eq!(
            actions,
            [
                (1, "mc.origin", 0),
                (2, "mc.forward", 72_000),
                (3, "mc.receive", 0)
            ]
        );
        let mut obstructed_links = links.to_vec();
        obstructed_links.retain(|&link| link != (2, 3));
        assert_eq!(obstructed_links, [(1, 2), (4, 2), (4, 5)]);
        let obstructed = matched_controls(&s, &obstructed_links);
        assert_eq!(quiet.scenario_digest, obstructed.scenario_digest);
        assert_eq!(
            (quiet.summary.eligible, obstructed.summary.eligible),
            (1, 1)
        );
        assert_eq!(quiet.recipients[0].delivery, Outcome::Timely);
        assert_eq!(obstructed.recipients[0].delivery, Outcome::Missed);
        assert_eq!(quiet.traffic_digest, obstructed.traffic_digest);
        assert_ne!(quiet.propagation_digest, obstructed.propagation_digest);

        let mut busy = s.clone();
        busy.traffic = (0..80)
            .map(|i| {
                let mut msg = s.traffic[0].clone();
                msg.id += i;
                msg
            })
            .collect();
        let saturated = experiment(busy, &links);
        assert_eq!(saturated.nodes[1].busy_us, Some(1_947_975));
        assert_eq!(
            (
                saturated.summary.timely,
                saturated.summary.late,
                saturated.summary.missed
            ),
            (1, 1, 78)
        );
        assert!(saturated.trace.iter().any(|r| matches!(
            r.decision,
            Decision::Drop(crate::simulation::access::Reason::Full)
        )));

        s.ruleset = 2;
        s.endpoints.retain(|n| matches!(n.id, 1 | 3));
        s.observation.end_us = 5_000_000;
        s.traffic[0].packet = PacketClass::Direct;
        s.traffic[0].direct = Some(DirectSettings::MeshCore {
            path: Some(vec![]),
            retry: CompanionRetry::Repeat,
        });
        let normal = experiment(s.clone(), &[(1, 3), (3, 1)]);
        let weak = experiment(s, &[(1, 3)]);
        assert_eq!(normal.summary.confirmed, 1);
        assert_eq!(
            (
                weak.summary.timely,
                weak.summary.confirmed,
                weak.summary.retries
            ),
            (1, 0, Some(1))
        );
    }
}
