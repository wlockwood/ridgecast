//! Run setup: worker stores and the per-node noise floors.

use super::context::RunContext;
use crate::calc_phases::{CalcPhase, PhaseUpdate};
use crate::engine::landcover::LandCoverManager;
use crate::engine::link_cache::LinkCache;
use crate::engine::terrain::TerrainManager;
use crate::graph::models::ResolvedNodeProfile;
use crate::jobs::CalcMessage;
use rayon::prelude::*;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

/// Hands the tiles a worker's terrain store decoded back to the store it was
/// forked from, however the run ends. Without this every run decoded the same
/// large terrain tiles again, which dominated a run whose LiDAR was cached.
pub(super) struct AdoptDecodedTerrain {
    main: Arc<TerrainManager>,
    worker: Arc<TerrainManager>,
}

impl Drop for AdoptDecodedTerrain {
    fn drop(&mut self) {
        self.main.adopt_link_cache_tiles(&self.worker);
    }
}

/// Gives a persistable run worker stores of its own.
///
/// Decoded provider caches can outlive replaced or evicted disk files.
/// Persistable calculations get fresh disk-backed worker stores; local
/// imports share their immutable, already validated payloads.
pub(super) fn fork_worker_stores(
    tm: Arc<TerrainManager>,
    lcm: Arc<LandCoverManager>,
    cache: &mut Option<Arc<LinkCache>>,
) -> (
    Arc<TerrainManager>,
    Option<AdoptDecodedTerrain>,
    Arc<LandCoverManager>,
) {
    let (tm, _keep_decoded_terrain) = if cache.is_some() {
        let worker = Arc::new(tm.fork_for_link_cache());
        let keep = AdoptDecodedTerrain {
            main: tm,
            worker: worker.clone(),
        };
        (worker, Some(keep))
    } else {
        (tm, None)
    };
    let lcm = if cache.is_some() {
        if let Some(fresh) = lcm.fork_for_link_cache() {
            Arc::new(fresh)
        } else {
            *cache = None;
            lcm
        }
    } else {
        lcm
    };
    (tm, _keep_decoded_terrain, lcm)
}

impl RunContext {
    /// Samples every receiver's noise floor and publishes the results.
    ///
    /// Returns `false` when the run was cancelled or its receiver went away.
    pub(super) fn sample_noise_floors(&mut self) -> bool {
        let nodes = &mut self.nodes;
        let noise_by_node = &mut self.noise_by_node;
        let global_freq = self.global_freq;
        let ambient_noise_config = &self.ambient_noise_config;
        let lcm = &self.lcm;
        let pop_mgr = &self.pop_mgr;
        let cancel = &self.cancel;
        let tx = &self.tx;
        let population_data_revision = self.population_data_revision;
        // Sample every receiver once per run. These queries can fetch and
        // decode NLCD tiles, so they deliberately live on this worker and
        // never on the egui thread. The resolved sensitivity field is the
        // threshold consumed by all existing link-budget gates; replacing
        // it here routes only the selected effective floor into SNR math.
        let node_count = nodes.len();
        let noise_progress = Mutex::new(0usize);
        let policy = crate::engine::download_tracker::current_download_policy();
        let task_cancel = crate::engine::download_tracker::current_task_cancellation();
        let sample_noise = |node: &ResolvedNodeProfile| {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let sample = || {
                crate::engine::download_tracker::with_download_policy(policy, || {
                    crate::engine::ambient_noise::calculate_for_node(
                        node,
                        node.radio.mhz(global_freq),
                        lcm,
                        Some(pop_mgr),
                        ambient_noise_config,
                        None,
                        0,
                    )
                })
            };
            let explanation = if let Some(flag) = &task_cancel {
                crate::engine::download_tracker::with_task_cancellation(flag.clone(), sample)
            } else {
                sample()
            };
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            // Serialize the count and publication together so concurrent node
            // completions cannot make progress jump backwards.
            let mut completed = noise_progress.lock().unwrap_or_else(|e| e.into_inner());
            *completed += 1;
            if tx
                .send(CalcMessage::Phases(vec![PhaseUpdate::counted(
                    CalcPhase::NoiseFloors,
                    *completed,
                    node_count,
                )]))
                .is_err()
            {
                cancel.store(true, Ordering::Release);
                return None;
            }
            Some(explanation)
        };
        let explanations: Option<Vec<_>> = if crate::engine::terrain::is_main_thread() {
            nodes.iter().map(sample_noise).collect()
        } else {
            nodes.par_iter().map(sample_noise).collect()
        };
        let Some(explanations) = explanations else {
            return false;
        };
        for (node, explanation) in nodes.iter_mut().zip(explanations) {
            node.rx_sensitivity_dbm = explanation.effective_noise_floor_dbm;
            noise_by_node.insert(node.id, explanation);
        }
        if cancel.load(Ordering::Relaxed)
            || tx
                .send(CalcMessage::NoiseResults(
                    noise_by_node.clone(),
                    population_data_revision,
                ))
                .is_err()
        {
            cancel.store(true, Ordering::Release);
            return false;
        }
        true
    }
}
