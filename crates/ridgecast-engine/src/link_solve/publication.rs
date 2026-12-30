//! Publishing a run's messages and recording what it reported.

use super::LINK_RECALCULATION_BATCH_SIZE;
use crate::engine::propagation::PropagationSettings;
use crate::graph::link_results::PairRecord;
use crate::graph::models::{DirectedLink, NodeId};
use crate::jobs::{CalcMessage, Wake};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;

/// The run's sender, noting what the run reports in its performance record.
/// Shadows the caller's sender inside [`super::LinkSolve::run`], with the same `send`.
pub(super) struct RecordingSender {
    pub(super) inner: Sender<CalcMessage>,
    pub(super) pending_records: Mutex<Vec<PairRecord>>,
    pub(super) record: Mutex<crate::perf_log::TaskRecord>,
}

impl RecordingSender {
    /// Opens the run's performance record around the caller's channel.
    pub(super) fn start(
        inner: Sender<CalcMessage>,
        node_count: usize,
        target: Option<NodeId>,
        propagation: &PropagationSettings,
    ) -> Self {
        let mut record = crate::perf_log::TaskRecord::start("link_solve");
        record.set("nodes", node_count);
        record.set(
            "scope",
            if target.is_some() {
                "one node"
            } else {
                "network"
            },
        );
        record.set("model", propagation.model.coverage_model().label());
        record.set("links", 0);
        Self {
            inner,
            pending_records: Mutex::new(Vec::new()),
            record: Mutex::new(record),
        }
    }

    pub(super) fn send_links(
        &self,
        links: Vec<DirectedLink>,
        cancel: &AtomicBool,
        wake: &Wake,
    ) -> bool {
        let mut links = links.into_iter();
        loop {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            let batch: Vec<_> = links.by_ref().take(LINK_RECALCULATION_BATCH_SIZE).collect();
            if batch.is_empty() {
                return true;
            }
            if self.send(CalcMessage::PartialResult(batch)).is_err() {
                return false;
            }
            wake.notify();
        }
    }

    pub(super) fn send_records(
        &self,
        records: Vec<PairRecord>,
        cancel: &AtomicBool,
        wake: &Wake,
    ) -> bool {
        let mut pending = self
            .pending_records
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for record in records {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            pending.push(record);
            if pending.len() == LINK_RECALCULATION_BATCH_SIZE {
                if self
                    .send(CalcMessage::LinkCacheRecords(std::mem::take(&mut *pending)))
                    .is_err()
                {
                    return false;
                }
                wake.notify();
            }
        }
        true
    }

    pub(super) fn flush_records(&self) {
        let records = std::mem::take(
            &mut *self
                .pending_records
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        );
        if !records.is_empty() {
            let _ = self.send(CalcMessage::LinkCacheRecords(records));
        }
    }

    pub(super) fn send(
        &self,
        message: CalcMessage,
    ) -> Result<(), std::sync::mpsc::SendError<CalcMessage>> {
        {
            let mut record = self.record();
            match &message {
                CalcMessage::Phases(updates) => {
                    for update in updates {
                        update.record(&mut record);
                    }
                }
                CalcMessage::PartialResult(links) => record.add("links", links.len() as u64),
                CalcMessage::Finished => record.finished(),
                _ => {}
            }
        }
        self.inner.send(message)
    }

    pub(super) fn record(&self) -> std::sync::MutexGuard<'_, crate::perf_log::TaskRecord> {
        self.record.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for RecordingSender {
    fn drop(&mut self) {
        // On interruption, preserve the final (<128) completed outcomes before
        // dropping the channel. A completed run flushes before Finished instead.
        self.flush_records();
    }
}
