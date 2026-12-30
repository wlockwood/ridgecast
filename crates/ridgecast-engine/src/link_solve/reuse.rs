//! Reusing links an earlier solve already produced.

use super::context::RunContext;
use crate::calc_phases::{CalcPhase, PhaseUpdate};
use crate::engine::link_cache::LinkKey;
use crate::graph::link_results::{NetworkLinkCache, PairOutcome, PairRecord};
use crate::graph::models::{DirectedLink, NodeId};
use crate::jobs::CalcMessage;
use std::collections::HashMap;
use std::sync::atomic::Ordering;

/// Links read back from a network file, with the
/// [`crate::engine::link_cache::LinkCache::network_inputs`] they were saved for.
pub struct SavedLinks {
    pub inputs: String,
    pub links: Vec<DirectedLink>,
    pub cache: Option<NetworkLinkCache>,
}

/// What a run knows about earlier results for the same inputs.
pub(super) struct ResumeState {
    /// Identity of the inputs this run solves.
    pub(super) link_inputs: String,
    pub(super) allow_saved_reuse: bool,
    /// A partial or complete earlier solve of exactly these inputs.
    pub(super) cache: Option<NetworkLinkCache>,
}

impl ResumeState {
    pub(super) fn known(&self) -> KnownPairs<'_> {
        KnownPairs(
            self.cache
                .as_ref()
                .map(NetworkLinkCache::index)
                .unwrap_or_default(),
        )
    }
}

/// Directed pairs whose earlier outcome can be reused as is.
pub(super) struct KnownPairs<'a>(HashMap<(NodeId, NodeId), &'a PairOutcome>);

impl KnownPairs<'_> {
    pub(super) fn get(&self, source: NodeId, target: NodeId) -> Option<&PairOutcome> {
        self.0
            .get(&(source, target))
            .copied()
            .filter(|outcome| outcome.reusable())
    }
}

impl RunContext {
    /// After noise sampling, so the identity covers the sampled floors that
    /// every saved SNR was computed against.
    pub(super) fn resume_state(&self, saved_links: &Option<SavedLinks>) -> ResumeState {
        let nodes = &self.nodes;
        let target = self.target;
        let global_freq = self.global_freq;
        let snr_marginal = self.snr_marginal;
        let ambient_noise_config = &self.ambient_noise_config;
        let propagation = &self.propagation;
        let lcc = &self.lcc;
        let link_inputs = crate::engine::link_cache::LinkCache::network_inputs(
            &crate::engine::link_cache::LinkCacheInputs {
                nodes,
                target,
                frequency_mhz: global_freq,
                cutoff_db: snr_marginal,
                ambient_noise: ambient_noise_config,
                propagation,
                land_cover: lcc,
                // Ignored by `network_inputs`, which omits the local data inventory on purpose.
                data: [0; 32],
            },
        );
        let allow_saved_reuse = !(propagation.model
            == crate::engine::propagation::PropagationModel::ItmLongleyRice
            && propagation.itm_dsm.coarse_global_obstruction);
        let resume_cache = saved_links
            .as_ref()
            .filter(|_| allow_saved_reuse)
            .filter(|saved| saved.inputs == link_inputs)
            .and_then(|saved| saved.cache.clone())
            .filter(|cache| {
                cache.inputs == link_inputs && cache.cutoff_db.to_bits() == snr_marginal.to_bits()
            })
            .and_then(|cache| cache.validated(&nodes.iter().map(|node| node.id).collect()))
            .map(NetworkLinkCache::reusable_snapshot);
        ResumeState {
            link_inputs,
            allow_saved_reuse,
            cache: resume_cache,
        }
    }

    /// Announces the (possibly resumed) link cache to the receiver. `false` when the
    /// receiver is gone.
    pub(super) fn start_link_cache(&self, resume: &ResumeState) -> bool {
        let snr_marginal = self.snr_marginal;
        let tx = &self.tx;
        let initial_cache = resume
            .cache
            .clone()
            .unwrap_or_else(|| NetworkLinkCache::new(resume.link_inputs.clone(), snr_marginal));
        !tx.send(CalcMessage::LinkCacheStarted(initial_cache))
            .is_err()
    }

    /// Saved or cached links are reused only if they could have come from this run: known
    /// endpoints, at or above the cutoff, and (for a one-node run) touching that node.
    fn reusable(&self, links: &[DirectedLink]) -> bool {
        let nodes = &self.nodes;
        let target = self.target;
        let snr_marginal = self.snr_marginal;
        let noise_by_node = &self.noise_by_node;
        links.iter().all(|link| {
            nodes.iter().any(|node| node.id == link.source_id)
                && noise_by_node.contains_key(&link.target_id)
                && link.path_loss_db.is_finite()
                && link.snr_db.is_finite()
                && link.rsl_dbm.is_finite()
                && link.snr_db >= snr_marginal
                && target.is_none_or(|id| link.source_id == id || link.target_id == id)
        })
    }

    /// Publishes links from an earlier solve of the same inputs instead of
    /// solving them again.
    fn publish_reused(
        &self,
        link_inputs: &str,
        mut links: Vec<DirectedLink>,
        total: usize,
        status: &str,
    ) {
        let snr_marginal = self.snr_marginal;
        let cancel = &self.cancel;
        let wake = &self.wake;
        let tx = &self.tx;
        let noise_by_node = &self.noise_by_node;
        for link in &mut links {
            link.receiver_noise = noise_by_node
                .get(&link.target_id)
                .map(crate::engine::ambient_noise::NoiseFloorSelection::from);
        }
        let records = links
            .iter()
            .map(|link| PairRecord {
                source: link.source_id,
                target: link.target_id,
                outcome: PairOutcome::evaluated(link.clone(), snr_marginal),
            })
            .collect();
        if !tx.send_records(records, cancel, wake) {
            return;
        }
        // Use the existing bounded output batches so applying a large hit
        // does not become one enormous UI update.
        if !tx.send_links(links, cancel, wake) {
            return;
        }
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let _ = tx.send(CalcMessage::Phases(
            [
                CalcPhase::PlanningLinks,
                CalcPhase::FetchingLidar,
                CalcPhase::BuildingSurfaces,
                CalcPhase::PreparingLinkProfiles,
                CalcPhase::SolvingLinks,
            ]
            .into_iter()
            .map(PhaseUpdate::skipped)
            .collect(),
        ));
        let _ = tx.send(CalcMessage::Progress(total, total, status.into()));
        self.finish(link_inputs);
        wake.notify();
    }

    /// Publishes links saved with the network or held in the link cache when they
    /// match this run's inputs. `true` when the run is complete.
    pub(super) fn reuse_existing_links(
        &self,
        resume: &ResumeState,
        saved_links: Option<SavedLinks>,
        initial_key: Option<LinkKey>,
        total: usize,
    ) -> bool {
        let link_inputs = &resume.link_inputs;
        let resume_cache = &resume.cache;
        let allow_saved_reuse = resume.allow_saved_reuse;
        let target = self.target;
        let link_lidar_storage = &self.link_lidar_storage;
        let tx = &self.tx;
        let cache = &self.cache;
        if target.is_none()
            && allow_saved_reuse
            && resume_cache.is_none()
            && let Some(saved) = saved_links
            && saved.inputs == *link_inputs
            && self.reusable(&saved.links)
        {
            tx.record().set("links_from", "saved_with_network");
            self.publish_reused(
                link_inputs,
                saved.links,
                total,
                "Reused links saved with this network",
            );
            return true;
        }
        if resume_cache.is_none()
            && let Some(cache) = &cache
            && let Some(key) = initial_key
            && let Some(cached) = cache.read(key)
            && self.key_for_current_data() == Some(key)
            && self.reusable(&cached.links)
        {
            *link_lidar_storage.lock().unwrap_or_else(|e| e.into_inner()) = cached.lidar_summary;
            tx.record().set("links_from", "link_cache");
            self.publish_reused(
                link_inputs,
                cached.links,
                total,
                "Reused cached network links",
            );
            return true;
        }
        false
    }
}
