//! A link attempt is a single on-air send to one intended listener.
//! Application origins, acknowledgments and sequence gaps do not define sends.
use super::*;
use crate::analysis::observations::{Event, ObservationSet};
use chrono::{DateTime, FixedOffset};
use std::collections::BTreeSet;

#[derive(Default, Debug)]
pub struct Delivery {
    pub delivered: usize,
    pub eligible: usize,
    pub unmatched_receptions: usize,
    /// Same order as the source transmissions. A successful value indexes the
    /// original reception, or is None for a confirmed miss.
    pub attempts: Vec<Result<Option<usize>, &'static str>>,
}

impl Delivery {
    pub fn rate(&self) -> Option<f64> {
        if self.eligible != 0 {
            Some(self.delivered as f64 / self.eligible as f64)
        } else {
            None
        }
    }
}

type Key<'a> = [&'a str; 5];
fn key<'a>(sender: &'a str, receiver: &'a str, event: &'a Event) -> Option<Key<'a>> {
    Some([
        sender,
        receiver,
        event.channel.as_deref()?,
        event.packet_id.as_deref()?,
        event.attempt_id.as_deref()?,
    ])
}

// Preserve nanoseconds, including timestamps outside the i64 nanoseconds range.
fn ns(time: DateTime<FixedOffset>) -> i128 {
    i128::from(time.timestamp()) * 1_000_000_000 + i128::from(time.timestamp_subsec_nanos())
}

const HORIZON: i128 = 2_000_000_000;

// Receiver is mandatory. The remaining four identity fields may independently
// be missing. Store each partial once and probe at most 16 keys per miss.
type Partials<'a> = BTreeMap<[Option<&'a str>; 5], Vec<Option<i128>>>;

fn plausible(
    partials: &Partials<'_>,
    [sender, receiver, channel, packet, attempt]: Key<'_>,
    low: i128,
    high: i128,
) -> bool {
    !partials.is_empty()
        && (0u8..16).any(|mask| {
            let candidate = [
                (mask & 1 != 0).then_some(sender),
                Some(receiver),
                (mask & 2 != 0).then_some(channel),
                (mask & 4 != 0).then_some(packet),
                (mask & 8 != 0).then_some(attempt),
            ];
            partials.get(&candidate).is_some_and(|times| {
                // Untimed reports sort first and cannot be ruled out by time.
                if times.first() == Some(&None) {
                    return true;
                }
                let offset = times.partition_point(|t| *t < Some(low));
                times.get(offset).is_some_and(|t| *t <= Some(high))
            })
        })
}

pub(crate) fn join(
    set: &ObservationSet,
    cancel: &CancellationToken,
) -> Result<Delivery, AnalysisError> {
    let mut report = Delivery {
        unmatched_receptions: set.receptions.len(),
        ..Default::default()
    };
    // Clock error is per endpoint. Compare the entire uncertainty envelope
    // against one continuous certified interval, never just the send instant.
    let uncertainty = set
        .manifest
        .metadata
        .clock_error_ms
        .filter(|ms| (0.0..=1000.).contains(ms))
        .map(|ms| (ms * 2_000_000.).ceil() as i128);
    let mut windows = BTreeMap::<_, Vec<(i128, i128)>>::new();
    for window in &set.monitoring_windows {
        cancel.check()?;
        if let Some(channel) = window.event.channel.as_deref() {
            windows
                .entry((window.receiver.as_str(), channel))
                .or_default()
                .push((ns(window.start), ns(window.end)));
        }
    }
    for entries in windows.values_mut() {
        cancel.check()?;
        entries.sort_unstable();
        entries.dedup_by(|later, earlier| {
            if later.0 > earlier.1 {
                return false;
            }
            earlier.1 = earlier.1.max(later.1);
            true
        });
    }

    let mut received = BTreeMap::<_, Vec<(i128, usize)>>::new();
    let mut incomplete = Partials::new();
    for (index, rx) in set.receptions.iter().enumerate() {
        cancel.check()?;
        let k = rx
            .sender
            .as_deref()
            .and_then(|s| key(s, &rx.receiver, &rx.event));
        match (k, rx.event.at) {
            (Some(k), Some(at)) => received.entry(k).or_default().push((ns(at), index)),
            _ => {
                let partial = [
                    rx.sender.as_deref(),
                    Some(rx.receiver.as_str()),
                    rx.event.channel.as_deref(),
                    rx.event.packet_id.as_deref(),
                    rx.event.attempt_id.as_deref(),
                ];
                incomplete
                    .entry(partial)
                    .or_default()
                    .push(rx.event.at.map(ns));
            }
        }
    }
    let mut sent = BTreeMap::<_, Vec<i128>>::new();
    let mut untimed = BTreeSet::new();
    for tx in &set.transmissions {
        cancel.check()?;
        if let Some(k) = key(&tx.sender, &tx.receiver, &tx.event) {
            if let Some(at) = tx.event.at {
                sent.entry(k).or_default().push(ns(at));
            } else {
                untimed.insert(k);
            }
        }
    }
    for times in sent.values_mut() {
        cancel.check()?;
        times.sort_unstable();
    }
    for times in received.values_mut() {
        cancel.check()?;
        times.sort_unstable();
    }
    for times in incomplete.values_mut() {
        cancel.check()?;
        times.sort_unstable();
    }
    for tx in &set.transmissions {
        cancel.check()?;
        let outcome = (|| {
            let u = uncertainty.ok_or("clock error unknown or above 1000 ms")?;
            let at = ns(tx.event.at.ok_or("missing send time")?);
            let k =
                key(&tx.sender, &tx.receiver, &tx.event).ok_or("incomplete attempt identity")?;
            let low = at - u;
            let high = at + HORIZON + u;
            let duplicate = HORIZON + 2 * u;
            let times = &sent[&k];
            if untimed.contains(&k)
                || times.partition_point(|t| *t <= at + duplicate)
                    - times.partition_point(|t| *t < at - duplicate)
                    > 1
            {
                return Err("overlapping attempts");
            }
            let covered = windows.get(&(k[1], k[2])).is_some_and(|entries| {
                let i = entries.partition_point(|(start, _)| *start <= low);
                i > 0 && entries[i - 1].1 > high
            });
            if !covered {
                return Err("incomplete listening or logging");
            }
            let reports = received.get(&k).map(Vec::as_slice).unwrap_or_default();
            let matching = &reports[reports.partition_point(|(t, _)| *t < low)
                ..reports.partition_point(|(t, _)| *t <= high)];
            match matching {
                [] if plausible(&incomplete, k, low, high) => Err("unidentified reception"),
                [] => Ok(None),
                [(time, index)] if *time - u >= at && *time + u <= at + HORIZON => Ok(Some(*index)),
                [_] => Err("clock ambiguity"),
                _ => Err("multiple matching receptions"),
            }
        })();
        if let Ok(hit) = outcome {
            report.eligible += 1;
            if hit.is_some() {
                report.delivered += 1;
                report.unmatched_receptions -= 1;
            }
        }
        report.attempts.push(outcome);
    }
    Ok(report)
}
