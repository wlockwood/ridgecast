//! State shared by the phases of one run.

use super::publication::RecordingSender;
use super::reuse::{KnownPairs, ResumeState};
use super::screening::PairScreen;
use crate::engine::ambient_noise::{AmbientNoiseConfig, NoiseFloorExplanation};
use crate::engine::landcover::{LandCoverConfig, LandCoverManager};
use crate::engine::link_cache::{LinkCache, LinkKey};
use crate::engine::population::PopulationManager;
use crate::engine::terrain::TerrainManager;
use crate::graph::models::{NodeId, ResolvedNodeProfile};
use crate::jobs::{CalcMessage, Wake};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Everything a run reads while it works, owned for the whole run.
///
/// `tx` is declared first so it drops first: its `Drop` flushes the last
/// pair records before anything else the run held is released.
pub(super) struct RunContext {
    pub(super) tx: RecordingSender,
    pub(super) cache: Option<Arc<LinkCache>>,
    pub(super) nodes: Vec<ResolvedNodeProfile>,
    pub(super) target: Option<NodeId>,
    pub(super) global_freq: f64,
    pub(super) snr_marginal: f64,
    pub(super) ambient_noise_config: AmbientNoiseConfig,
    pub(super) propagation: crate::engine::propagation::PropagationSettings,
    pub(super) lcc: LandCoverConfig,
    pub(super) tm: Arc<TerrainManager>,
    pub(super) lcm: Arc<LandCoverManager>,
    pub(super) pop_mgr: Arc<PopulationManager>,
    pub(super) link_lidar_storage: Arc<Mutex<Option<String>>>,
    pub(super) population_data_revision: usize,
    pub(super) propagation_status: String,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) wake: Wake,
    pub(super) noise_by_node: HashMap<NodeId, NoiseFloorExplanation>,
}

/// What the run has decided before it starts evaluating pairs.
pub(super) struct PairPlan<'a> {
    pub(super) resume: &'a ResumeState,
    pub(super) known: KnownPairs<'a>,
    pub(super) screen: PairScreen,
    /// Directed pairs the run reports against.
    pub(super) total: usize,
    pub(super) initial_key: Option<LinkKey>,
}

impl RunContext {
    /// Flushes buffered records, then reports the inputs identity and completion.
    pub(super) fn finish(&self, link_inputs: &str) {
        let tx = &self.tx;
        tx.flush_records();
        let _ = tx.send(CalcMessage::LinkInputs(link_inputs.to_string()));
        let _ = tx.send(CalcMessage::Finished);
    }

    /// Cache key over the inputs plus a fingerprint of the terrain and land-cover data on
    /// disk right now. `None` when there is no cache, the fingerprint cannot be taken, or
    /// the run was cancelled. Called again after planning to detect data changing mid-run.
    pub(super) fn key_for_current_data(&self) -> Option<LinkKey> {
        let nodes = &self.nodes;
        let target = self.target;
        let global_freq = self.global_freq;
        let snr_marginal = self.snr_marginal;
        let ambient_noise_config = &self.ambient_noise_config;
        let propagation = &self.propagation;
        let lcc = &self.lcc;
        let tm = &self.tm;
        let lcm = &self.lcm;
        let cancel = &self.cancel;
        let cache = &self.cache;
        let cache = cache.as_ref()?;
        let data = cache.source_fingerprint(tm, lcm, propagation, nodes, || {
            !cancel.load(Ordering::Relaxed)
        })?;
        Some(crate::engine::link_cache::LinkCache::key(
            &crate::engine::link_cache::LinkCacheInputs {
                nodes,
                target,
                frequency_mhz: global_freq,
                cutoff_db: snr_marginal,
                ambient_noise: ambient_noise_config,
                propagation,
                land_cover: lcc,
                data,
            },
        ))
    }

    /// Counts the directed pairs the run reports against: exactly the pairs the solve
    /// loop visits, so `completed` reaches `total` when the run finishes.
    ///
    /// `None` when there is nothing left to solve: the run was cancelled, no pair can
    /// link (the run is finished here) or the receiver is gone.
    pub(super) fn announce_pairs(&self, link_inputs: &str) -> Option<usize> {
        let nodes = &self.nodes;
        let target = self.target;
        let propagation_status = &self.propagation_status;
        let cancel = &self.cancel;
        let wake = &self.wake;
        let tx = &self.tx;
        // Directed pairs the run reports against: exactly the pairs the solve loop below visits,
        // so `completed` reaches `total` when the run finishes.
        let total = nodes
            .iter()
            .take_while(|_| !cancel.load(Ordering::Relaxed))
            .flat_map(|src| nodes.iter().map(move |dst| (src, dst)))
            .filter(|(src, dst)| {
                src.id != dst.id && src.radio.pair_mhz(dst.radio, self.global_freq).is_some()
            })
            .filter(|(src, dst)| crate::engine::link_budget::node_types_can_link(src, dst))
            .filter(|(src, dst)| {
                target
                    .as_ref()
                    .is_none_or(|target_id| &src.id == target_id || &dst.id == target_id)
            })
            .count();

        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        tx.record().set("pairs", total);
        tx.record().set("links_from", "solved");
        if total == 0 {
            self.finish(link_inputs);
            wake.notify();
            return None;
        }
        if tx
            .send(CalcMessage::Progress(0, total, propagation_status.clone()))
            .is_err()
        {
            return None;
        }
        Some(total)
    }
}
