//! Sparse, portable evidence for directed link solves, including negative results.
//! Absence is unknown; successful completion is never inferred from an absent edge.

use super::models::{DirectedLink, NodeId};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

const VERSION: u32 = 1;
pub const MAX_RECORDS: usize = 1_000_000;
pub const BATCH_SIZE: usize = 128;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PruneReason {
    OptimisticFreeSpace,
    RadioHorizon,
    BareEarthTerrain,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableReason {
    IncompleteData,
    NonFiniteCalculation,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PairOutcome {
    Passing { link: DirectedLink },
    BelowMargin { link: DirectedLink },
    Pruned { reason: PruneReason },
    Unavailable { reason: UnavailableReason },
}

impl PairOutcome {
    pub fn evaluated(mut link: DirectedLink, cutoff: f64) -> Self {
        // Explanations are reconstructed from current receiver inputs on reuse;
        // keeping one per pair needlessly multiplies the network file size.
        link.receiver_noise = None;
        if !finite_link(&link) {
            return Self::Unavailable {
                reason: UnavailableReason::NonFiniteCalculation,
            };
        }
        if link.snr_db >= cutoff {
            Self::Passing { link }
        } else {
            Self::BelowMargin { link }
        }
    }
    pub fn link(&self) -> Option<&DirectedLink> {
        match self {
            Self::Passing { link } | Self::BelowMargin { link } => Some(link),
            _ => None,
        }
    }
    pub fn reusable(&self) -> bool {
        !matches!(self, Self::Unavailable { .. })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairRecord {
    pub source: NodeId,
    pub target: NodeId,
    #[serde(flatten)]
    pub outcome: PairOutcome,
}

/// Immutable bounded batches keep captures constant-time. Appending while a
/// save holds a snapshot copies only the Arc list, never earlier pair records.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NetworkLinkCache {
    pub version: u32,
    pub inputs: String,
    pub cutoff_db: f64,
    batches: Arc<Vec<Arc<Vec<PairRecord>>>>,
    #[serde(skip)]
    count: usize,
}

impl Drop for NetworkLinkCache {
    fn drop(&mut self) {
        // A document replacement can release hundreds of thousands of records.
        // Last-owner retirement belongs off the painted application thread.
        if Arc::strong_count(&self.batches) == 1 && crate::engine::terrain::is_main_thread() {
            let batches = std::mem::take(&mut self.batches);
            rayon::spawn(move || drop(batches));
        }
    }
}

impl NetworkLinkCache {
    pub fn new(inputs: String, cutoff_db: f64) -> Self {
        Self {
            version: VERSION,
            inputs,
            cutoff_db,
            batches: Arc::default(),
            count: 0,
        }
    }
    pub fn len(&self) -> usize {
        self.count
    }
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
    pub fn records(&self) -> impl DoubleEndedIterator<Item = &PairRecord> {
        self.batches.iter().flat_map(|batch| batch.iter())
    }
    pub fn get(&self, source: NodeId, target: NodeId) -> Option<&PairOutcome> {
        self.records()
            .rev()
            .find(|record| record.source == source && record.target == target)
            .map(|record| &record.outcome)
    }
    pub fn append(&mut self, records: Vec<PairRecord>) {
        let cutoff = self.cutoff_db;
        let mut records = records
            .into_iter()
            .filter(|record| valid_record(record, cutoff));
        loop {
            let room = MAX_RECORDS.saturating_sub(self.count).min(BATCH_SIZE);
            if room == 0 {
                break;
            }
            let batch: Vec<_> = records.by_ref().take(room).collect();
            if batch.is_empty() {
                break;
            }
            self.count += batch.len();
            Arc::make_mut(&mut self.batches).push(Arc::new(batch));
        }
    }

    /// Worker-only validation on load. Invalid optional evidence is discarded,
    /// leaving authored nodes/settings and the meaning of missing pairs intact.
    pub fn validated(mut self, nodes: &HashSet<NodeId>) -> Option<Self> {
        if self.version != VERSION
            || self.inputs.len() != 64
            || !self.inputs.bytes().all(|b| b.is_ascii_hexdigit())
            || !self.cutoff_db.is_finite()
        {
            return None;
        }
        self.count = self.batches.iter().map(|batch| batch.len()).sum();
        if self.count > MAX_RECORDS
            || self.records().any(|record| {
                !nodes.contains(&record.source)
                    || !nodes.contains(&record.target)
                    || !valid_record(record, self.cutoff_db)
            })
        {
            return None;
        }
        Some(self)
    }
    /// Worker-side size fallback for optional evidence. Share full batches;
    /// clone at most one bounded tail. Omitted pairs remain unknown on reopen.
    pub fn truncated(&self, keep: usize) -> Self {
        let mut copy = Self::new(self.inputs.clone(), self.cutoff_db);
        let mut batches = Vec::new();
        let mut remaining = keep;
        for batch in self.batches.iter() {
            if remaining == 0 {
                break;
            }
            let kept = remaining.min(batch.len());
            batches.push(if kept == batch.len() {
                batch.clone()
            } else {
                Arc::new(batch[..kept].to_vec())
            });
            remaining -= kept;
            copy.count += kept;
        }
        copy.batches = Arc::new(batches);
        copy
    }

    /// Worker-only compaction before resume. Old unavailable observations are
    /// re-opened as unknown until retried, so retries do not consume append
    /// history or prevent successful replacement at the record cap.
    pub fn reusable_snapshot(self) -> Self {
        let mut latest: Vec<_> = self
            .index()
            .into_iter()
            .filter(|(_, outcome)| outcome.reusable())
            .map(|((source, target), outcome)| PairRecord {
                source,
                target,
                outcome: outcome.clone(),
            })
            .collect();
        latest.sort_unstable_by_key(|record| (record.source, record.target));
        let mut compact = Self::new(self.inputs.clone(), self.cutoff_db);
        compact.append(latest);
        compact
    }
    /// Worker-only index: last record wins, so a retried unavailable pair can
    /// become evaluated without modifying any batch held by a save snapshot.
    pub fn index(&self) -> HashMap<(NodeId, NodeId), &PairOutcome> {
        self.records()
            .map(|record| ((record.source, record.target), &record.outcome))
            .collect()
    }
}

fn finite_link(link: &DirectedLink) -> bool {
    link.path_loss_db.is_finite() && link.snr_db.is_finite() && link.rsl_dbm.is_finite()
}
fn valid_record(record: &PairRecord, cutoff: f64) -> bool {
    if record.source == record.target {
        return false;
    }
    match &record.outcome {
        PairOutcome::Passing { link } | PairOutcome::BelowMargin { link } => {
            finite_link(link)
                && link.source_id == record.source
                && link.target_id == record.target
                && (matches!(&record.outcome, PairOutcome::Passing { .. })
                    == (link.snr_db >= cutoff))
        }
        _ => true,
    }
}

/// Compatibility boundary for optional evidence: discard unsupported shapes,
/// never prevent an otherwise valid network from opening.
pub fn deserialize_optional<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<NetworkLinkCache>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn record(source: NodeId, target: NodeId, snr: f64) -> PairRecord {
        PairRecord {
            source,
            target,
            outcome: PairOutcome::evaluated(
                DirectedLink {
                    source_id: source,
                    target_id: target,
                    snr_db: snr,
                    path_loss_db: 100.0,
                    rsl_dbm: -90.0,
                    receiver_noise: None,
                    provenance: Default::default(),
                },
                10.0,
            ),
        }
    }
    #[test]
    fn resume_compacts_duplicate_history_and_reopens_unavailable_pairs_for_retry() {
        let mut cache = NetworkLinkCache::new("d".repeat(64), 10.0);
        cache.append(vec![
            record(1, 2, 1.0),
            record(1, 2, 20.0),
            record(2, 1, f64::NAN),
        ]);
        let compact = cache.reusable_snapshot();
        assert_eq!(compact.len(), 1);
        assert!(matches!(
            compact.get(1, 2),
            Some(PairOutcome::Passing { .. })
        ));
        assert!(compact.get(2, 1).is_none());
    }

    #[test]
    fn partial_json_and_yaml_distinguish_below_margin_pruned_and_unknown() {
        let mut cache = NetworkLinkCache::new("a".repeat(64), 10.0);
        cache.append(vec![
            record(1, 2, 9.0),
            record(2, 1, 10.0),
            PairRecord {
                source: 1,
                target: 3,
                outcome: PairOutcome::Pruned {
                    reason: PruneReason::RadioHorizon,
                },
            },
        ]);
        for encoded in [
            serde_json::to_string(&cache).unwrap(),
            serde_yaml::to_string(&cache).unwrap(),
        ] {
            let copy: NetworkLinkCache = if encoded.starts_with('{') {
                serde_json::from_str(&encoded).unwrap()
            } else {
                serde_yaml::from_str(&encoded).unwrap()
            };
            let copy = copy.validated(&HashSet::from([1, 2, 3])).unwrap();
            assert!(
                matches!(copy.get(1,2),Some(PairOutcome::BelowMargin {link}) if link.snr_db==9.0)
            );
            assert!(matches!(copy.get(2, 1), Some(PairOutcome::Passing { .. })));
            assert!(matches!(copy.get(1, 3), Some(PairOutcome::Pruned { .. })));
            assert!(copy.get(3, 1).is_none());
            assert_eq!(copy.len(), 3);
        }
    }
    #[test]
    fn appending_partial_results_does_not_clone_records_held_by_a_save() {
        let mut cache = NetworkLinkCache::new("b".repeat(64), 10.0);
        cache.append(vec![record(1, 2, 20.0)]);
        let snapshot = cache.clone();
        cache.append(vec![record(2, 1, 1.0)]);
        assert!(Arc::ptr_eq(&snapshot.batches[0], &cache.batches[0]));
        assert!(snapshot.get(2, 1).is_none());
        assert!(matches!(
            cache.get(2, 1),
            Some(PairOutcome::BelowMargin { .. })
        ));
    }
    #[test]
    fn invalid_optional_cache_is_rejected_and_failed_work_is_retryable() {
        let mut cache = NetworkLinkCache::new("c".repeat(64), 10.0);
        cache.append(vec![record(1, 2, f64::NAN)]);
        assert!(!cache.get(1, 2).unwrap().reusable());
        assert!(cache.clone().validated(&HashSet::from([1])).is_none());
        cache.version = VERSION + 1;
        assert!(cache.validated(&HashSet::from([1, 2])).is_none());
    }
}
