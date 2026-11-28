//! Solving every directed link in a network.
//!
//! An all-pairs recalculation is the operation behind "which of these sites can
//! actually talk to each other". It samples a terrain profile for every pair
//! that could plausibly close, composes clutter over it from land cover and any
//! measured LiDAR surface, and runs the configured propagation model across the
//! result.
//!
//! It lives at the crate root rather than in `app` because nothing about it is
//! interactive. The desktop application and a headless caller need identical
//! answers, and the cost of a run is dominated by terrain and LiDAR I/O that has
//! nothing to do with a user interface.
//!
//! # Shape of a run
//!
//! 1. Sample each receiver's noise floor once, and use it as that node's
//!    threshold for the rest of the run.
//! 2. Plan the LiDAR the whole run needs and fetch the shortfall in one phase, so
//!    a run's network cost is paid once against a total known in advance.
//! 3. Solve the pairs in bounded batches, publishing each batch as it lands.
//!
//! Progress arrives as [`CalcMessage`] values on the channel the caller supplies;
//! [`Wake`] is nudged whenever there is something new to look at.

use crate::calc_phases::{CalcPhase, PhaseUpdate};
use crate::engine::ambient_noise::AmbientNoiseConfig;
use crate::engine::landcover::{LandCoverConfig, LandCoverManager};
use crate::engine::link_budget::{FREE_SPACE_GATE_MARGIN_DB, free_space_link_ceiling_db};
use crate::engine::parallel::{LinkProfile, calculate_links_parallel_with_settings};
use crate::engine::population::PopulationManager;
use crate::engine::terrain::TerrainManager;
use crate::graph::models::{DirectedLink, NodeId, ResolvedNodeProfile};
use crate::jobs::{CalcMessage, Wake};
use rayon::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

mod proto_links;
use crate::graph::link_results::{
    NetworkLinkCache, PairOutcome, PairRecord, PruneReason, UnavailableReason,
};
use proto_links::ProtoLinkGate;
mod optimization;

/// Bounds the terrain profiles retained by an all-pairs link recalculation.
///
/// Radio Mobile networks can contain hundreds of units. Building every directed
/// pair before evaluating any of them makes memory grow quadratically and can
/// starve a renderer of even small staging-buffer allocations.
const LINK_RECALCULATION_BATCH_SIZE: usize = 128;

#[cfg(test)]
mod landcover_tests;
#[cfg(test)]
mod optimization_tests;
#[cfg(test)]
mod planning_tests;
#[cfg(test)]
mod proto_links_tests;
#[cfg(test)]
mod terrain_request_tests;

/// Prepare a whole sampled path in bounded groups. A request failure retains
/// legacy source fallback for the solver but prevents persisting an incomplete run.
#[cfg(test)]
fn prepared_link_profile(
    terrain: &TerrainManager,
    path: [crate::engine::terrain::GeoPoint; 2],
    count: usize,
    cancel: &AtomicBool,
) -> (Vec<crate::engine::terrain::ElevationSample>, bool) {
    prepared_link_profile_with_session(terrain, &mut None, path, count, cancel)
}

fn prepared_link_profile_with_session(
    terrain: &TerrainManager,
    session: &mut Option<crate::engine::terrain::TerrainBatchRequest>,
    path: [crate::engine::terrain::GeoPoint; 2],
    count: usize,
    cancel: &AtomicBool,
) -> (Vec<crate::engine::terrain::ElevationSample>, bool) {
    use crate::engine::terrain::{
        ElevationSample, ProfileSampling, TerrainReadError, TerrainSampleStatus,
    };
    let active = || !cancel.load(Ordering::Relaxed);
    let sampled = match session {
        Some(session) => session.sample_profile(&path, ProfileSampling::Count(count), &active),
        None => terrain.sample_profile(&path, ProfileSampling::Count(count), &active),
    };
    match sampled {
        Ok(profile) => {
            let complete = profile
                .iter()
                .all(|p| p.sample.status == TerrainSampleStatus::Ready);
            (
                profile
                    .into_iter()
                    .map(|p| ElevationSample {
                        elevation_m: p.sample.elevation_m.unwrap_or(f64::NAN),
                        source: p.sample.source,
                    })
                    .collect(),
                complete,
            )
        }
        Err(TerrainReadError::Canceled) => (Vec::new(), false),
        Err(_) => {
            if cancel.load(Ordering::Relaxed) {
                return (Vec::new(), false);
            }
            (
                terrain.generate_profile_samples(
                    path[0].lat,
                    path[0].lon,
                    path[1].lat,
                    path[1].lon,
                    count,
                    None,
                    0,
                ),
                false,
            )
        }
    }
}

/// One all-pairs link recalculation, owning everything it needs.
///
/// Every field is owned or an `Arc`, so a run borrows nothing from its caller and
/// can be handed to a thread wholesale.
pub struct LinkSolve {
    /// Replaceable completed results; all cache operations run on this worker.
    pub cache: Option<Arc<crate::engine::link_cache::LinkCache>>,
    /// Resolved participants, already filtered to those that should take part.
    /// Their `rx_sensitivity_dbm` is replaced by the modelled noise floor during
    /// the run, which is what every link-budget gate downstream compares against.
    pub nodes: Vec<ResolvedNodeProfile>,
    /// When set, only pairs touching this node are solved.
    pub target: Option<NodeId>,
    pub frequency_mhz: f64,
    pub snr_marginal_db: f64,
    pub ambient_noise: AmbientNoiseConfig,
    pub propagation: crate::engine::propagation::PropagationSettings,
    pub land_cover_config: LandCoverConfig,
    pub terrain: Arc<TerrainManager>,
    pub land_cover: Arc<LandCoverManager>,
    pub population: Arc<PopulationManager>,
    /// Filled with a description of the LiDAR the run needs, for a caller that
    /// wants to show it while the run continues.
    pub lidar_storage: Arc<Mutex<Option<String>>>,
    /// Captured before sampling, not after: a tile that lands mid-pass may have
    /// reached some nodes and missed others, and recording the later revision
    /// would mark that mixed result as current.
    pub population_data_revision: usize,
    /// The status line shown while the model runs, which names the model.
    pub propagation_status: String,
    pub cancel: Option<Arc<AtomicBool>>,
    /// Links saved with the network being opened. A whole-network run reuses
    /// them when they were computed for exactly this run's inputs.
    pub saved_links: Option<SavedLinks>,
}

/// The run's sender, noting what the run reports in its performance record.
/// Shadows the caller's sender inside [`LinkSolve::run`], with the same `send`.
struct RecordingSender {
    inner: Sender<CalcMessage>,
    pending_records: Mutex<Vec<PairRecord>>,
    record: Mutex<crate::perf_log::TaskRecord>,
}

impl RecordingSender {
    fn send_links(&self, links: Vec<DirectedLink>, cancel: &AtomicBool, wake: &Wake) -> bool {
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

    fn send_records(&self, records: Vec<PairRecord>, cancel: &AtomicBool, wake: &Wake) -> bool {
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

    fn flush_records(&self) {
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

    fn send(&self, message: CalcMessage) -> Result<(), std::sync::mpsc::SendError<CalcMessage>> {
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

    fn record(&self) -> std::sync::MutexGuard<'_, crate::perf_log::TaskRecord> {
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

/// Hands the tiles a worker's terrain store decoded back to the store it was
/// forked from, however the run ends. Without this every run decoded the same
/// large terrain tiles again, which dominated a run whose LiDAR was cached.
struct AdoptDecodedTerrain {
    main: Arc<TerrainManager>,
    worker: Arc<TerrainManager>,
}

impl Drop for AdoptDecodedTerrain {
    fn drop(&mut self) {
        self.main.adopt_link_cache_tiles(&self.worker);
    }
}

/// Links read back from a network file, with the
/// [`crate::engine::link_cache::LinkCache::network_inputs`] they were saved for.
pub struct SavedLinks {
    pub inputs: String,
    pub links: Vec<DirectedLink>,
    pub cache: Option<NetworkLinkCache>,
}

impl LinkSolve {
    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Solves the network, publishing progress on `tx` until it finishes.
    ///
    /// Blocks for the whole run, so callers put it on a thread of its own. A
    /// caller that drops the receiver ends the run early, which is how
    /// cancellation works here.
    pub fn run(self, tx: Sender<CalcMessage>, wake: Wake) {
        // Destructured into the names the solve uses so it reads as one piece of
        // arithmetic rather than a long chain of field accesses.
        let Self {
            mut cache,
            mut nodes,
            target,
            frequency_mhz: global_freq,
            snr_marginal_db: snr_marginal,
            ambient_noise: ambient_noise_config,
            propagation,
            land_cover_config: lcc,
            terrain: tm,
            land_cover: lcm,
            population: pop_mgr,
            lidar_storage: link_lidar_storage,
            population_data_revision,
            propagation_status,
            cancel,
            saved_links,
        } = self;
        // Decoded provider caches can outlive replaced or evicted disk files.
        // Persistable calculations get fresh disk-backed worker stores; local
        // imports share their immutable, already validated payloads.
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
                cache = None;
                lcm
            }
        } else {
            lcm
        };
        let cancel = cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let tx = {
            let mut record = crate::perf_log::TaskRecord::start("link_solve");
            record.set("nodes", nodes.len());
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
            RecordingSender {
                inner: tx,
                pending_records: Mutex::new(Vec::new()),
                record: Mutex::new(record),
            }
        };
        let _snapshot = crate::engine::propagation::enter_settings_snapshot(propagation.clone());

        let _download_trigger = crate::engine::download_tracker::set_download_trigger(
            crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
        );
        // Sample every receiver once per run. These queries can fetch and
        // decode NLCD tiles, so they deliberately live on this worker and
        // never on the egui thread. The resolved sensitivity field is the
        // threshold consumed by all existing link-budget gates; replacing
        // it here routes only the selected effective floor into SNR math.
        let mut noise_by_node: std::collections::HashMap<
            crate::graph::models::NodeId,
            crate::engine::ambient_noise::NoiseFloorExplanation,
        > = std::collections::HashMap::new();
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
                        global_freq,
                        &lcm,
                        Some(&pop_mgr),
                        &ambient_noise_config,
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
            return;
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
            return;
        }

        // After noise sampling, so the identity covers the sampled floors that
        // every saved SNR was computed against.
        let link_inputs = crate::engine::link_cache::LinkCache::network_inputs(
            &crate::engine::link_cache::LinkCacheInputs {
                nodes: &nodes,
                target,
                frequency_mhz: global_freq,
                cutoff_db: snr_marginal,
                ambient_noise: &ambient_noise_config,
                propagation: &propagation,
                land_cover: &lcc,
                // Ignored by `network_inputs`, which omits the local data inventory on purpose.
                data: [0; 32],
            },
        );
        let resume_cache = saved_links
            .as_ref()
            .filter(|saved| saved.inputs == link_inputs)
            .and_then(|saved| saved.cache.clone())
            .filter(|cache| {
                cache.inputs == link_inputs && cache.cutoff_db.to_bits() == snr_marginal.to_bits()
            })
            .and_then(|cache| cache.validated(&nodes.iter().map(|node| node.id).collect()))
            .map(NetworkLinkCache::reusable_snapshot);
        let resume_index = resume_cache
            .as_ref()
            .map(NetworkLinkCache::index)
            .unwrap_or_default();
        let known = |source, target| {
            resume_index
                .get(&(source, target))
                .copied()
                .filter(|outcome| outcome.reusable())
        };
        let initial_cache = resume_cache
            .clone()
            .unwrap_or_else(|| NetworkLinkCache::new(link_inputs.clone(), snr_marginal));
        if tx
            .send(CalcMessage::LinkCacheStarted(initial_cache))
            .is_err()
        {
            return;
        }
        let finish = |tx: &RecordingSender| {
            tx.flush_records();
            let _ = tx.send(CalcMessage::LinkInputs(link_inputs.clone()));
            let _ = tx.send(CalcMessage::Finished);
        };
        // Saved or cached links are reused only if they could have come from this run: known
        // endpoints, at or above the cutoff, and (for a one-node run) touching that node.
        let reusable = |links: &[DirectedLink]| {
            links.iter().all(|link| {
                nodes.iter().any(|node| node.id == link.source_id)
                    && noise_by_node.contains_key(&link.target_id)
                    && link.path_loss_db.is_finite()
                    && link.snr_db.is_finite()
                    && link.rsl_dbm.is_finite()
                    && link.snr_db >= snr_marginal
                    && target.is_none_or(|id| link.source_id == id || link.target_id == id)
            })
        };
        // Publishes links from an earlier solve of the same inputs instead of
        // solving them again.
        let publish_reused = |mut links: Vec<DirectedLink>, total: usize, status: &str| {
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
            if !tx.send_records(records, &cancel, &wake) {
                return;
            }
            // Use the existing bounded output batches so applying a large hit
            // does not become one enormous UI update.
            if !tx.send_links(links, &cancel, &wake) {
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
            finish(&tx);
            wake.notify();
        };

        // Directed pairs the run reports against: exactly the pairs the solve loop below visits,
        // so `completed` reaches `total` when the run finishes.
        let total = nodes
            .iter()
            .take_while(|_| !cancel.load(Ordering::Relaxed))
            .flat_map(|src| nodes.iter().map(move |dst| (src, dst)))
            .filter(|(src, dst)| src.id != dst.id)
            .filter(|(src, dst)| crate::engine::link_budget::node_types_can_link(src, dst))
            .filter(|(src, dst)| {
                target
                    .as_ref()
                    .is_none_or(|target_id| &src.id == target_id || &dst.id == target_id)
            })
            .count();

        if cancel.load(Ordering::Relaxed) {
            return;
        }
        tx.record().set("pairs", total);
        tx.record().set("links_from", "solved");
        if total == 0 {
            finish(&tx);
            wake.notify();
            return;
        }
        if tx
            .send(CalcMessage::Progress(0, total, propagation_status.clone()))
            .is_err()
        {
            return;
        }

        // Cache key over the inputs plus a fingerprint of the terrain and land-cover data on
        // disk right now. `None` when there is no cache, the fingerprint cannot be taken, or
        // the run was cancelled. Called again after planning to detect data changing mid-run.
        let key_for_current_data = || {
            let cache = cache.as_ref()?;
            let data = cache.source_fingerprint(&tm, &lcm, &propagation, &nodes, || {
                !cancel.load(Ordering::Relaxed)
            })?;
            Some(crate::engine::link_cache::LinkCache::key(
                &crate::engine::link_cache::LinkCacheInputs {
                    nodes: &nodes,
                    target,
                    frequency_mhz: global_freq,
                    cutoff_db: snr_marginal,
                    ambient_noise: &ambient_noise_config,
                    propagation: &propagation,
                    land_cover: &lcc,
                    data,
                },
            ))
        };
        let initial_key = key_for_current_data();
        // A network opened with links saved for exactly these inputs skips
        // the solve, whatever has been downloaded elsewhere since.
        if target.is_none()
            && resume_cache.is_none()
            && let Some(saved) = saved_links
            && saved.inputs == link_inputs
            && reusable(&saved.links)
        {
            tx.record().set("links_from", "saved_with_network");
            publish_reused(saved.links, total, "Reused links saved with this network");
            return;
        }
        if resume_cache.is_none()
            && let Some(cache) = &cache
            && let Some(key) = initial_key
            && let Some(cached) = cache.read(key)
            && key_for_current_data() == Some(key)
            && reusable(&cached.links)
        {
            *link_lidar_storage.lock().unwrap_or_else(|e| e.into_inner()) = cached.lidar_summary;
            tx.record().set("links_from", "link_cache");
            publish_reused(cached.links, total, "Reused cached network links");
            return;
        }

        let mut proto_links =
            ProtoLinkGate::new(&tm, &lcm, &lcc, &propagation, global_freq, &cancel);
        tx.record()
            .set("proto_link_horizon_enabled", proto_links.enabled());
        tx.record().set("proto_link_horizon_boost_m", 50);
        tx.record().set("proto_links_pruned", 0);

        // Work out what the whole run needs from the providers before any
        // of it is fetched. Crops overlap heavily by construction, so
        // planning walks each octree once instead of once per crop, and
        // the answer is the real denominator for how much is left to do.
        //
        // Only the pairs that clear the free-space gate are included: the
        // rest will never ask for a corridor, and planning ground nothing
        // will read is how a plan becomes an over-estimate.
        let surface_context;
        let planning_inputs_complete = AtomicBool::new(true);
        {
            let gate = snr_marginal - FREE_SPACE_GATE_MARGIN_DB;
            let mut corridors = Vec::new();
            // These bare-earth profiles exist only to plan measured surfaces. An
            // ordinary terrain/ITM solve must not read the whole network once
            // here, churn the tile cache, then read it again in the real solve.
            let plan_surfaces = propagation.model
                == crate::engine::propagation::PropagationModel::ItmLongleyRice
                && propagation.itm_dsm.enabled();
            tx.record().set("surface_planning_required", plan_surfaces);
            let planning_nodes = if plan_surfaces { nodes.as_slice() } else { &[] };
            for (src_index, src) in planning_nodes.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                if tx
                    .send(CalcMessage::Phases(vec![PhaseUpdate::counted(
                        CalcPhase::PlanningLinks,
                        src_index,
                        nodes.len(),
                    )]))
                    .is_err()
                {
                    cancel.store(true, Ordering::Release);
                    return;
                }
                let mut candidates = Vec::new();
                for (dst_index, dst) in nodes.iter().enumerate().skip(src_index + 1) {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    if let Some(ref t) = target
                        && &src.id != t
                        && &dst.id != t
                    {
                        continue;
                    }
                    if !crate::engine::link_budget::node_types_can_link(src, dst) {
                        continue;
                    }
                    if known(src.id, dst.id).is_some() && known(dst.id, src.id).is_some() {
                        continue;
                    }
                    let distance_m = crate::engine::terrain::haversine_distance_m(
                        src.lat, src.lon, dst.lat, dst.lon,
                    );
                    if propagation.supports_optimistic_fspl_gate()
                        && free_space_link_ceiling_db(src, dst, global_freq, distance_m) < gate
                        && free_space_link_ceiling_db(dst, src, global_freq, distance_m) < gate
                    {
                        continue;
                    }
                    let keep = proto_links.keeps_pair(src, dst, distance_m);
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    if !keep {
                        tx.record().add("proto_surface_pairs_pruned", 1);
                        continue;
                    }
                    candidates.push((src_index, dst_index));
                }
                for chunk in candidates.chunks(LINK_RECALCULATION_BATCH_SIZE / 2) {
                    let planned = optimization::map_profile_pairs(
                        chunk,
                        &tm,
                        &cancel,
                        |session, src_index, dst_index| {
                            let src = &nodes[src_index];
                            let dst = &nodes[dst_index];
                            let _context = crate::engine::download_tracker::set_download_context(
                                crate::engine::download_tracker::DownloadContext::link_corridor(
                                    src, dst,
                                ),
                            );
                            let distance_m = crate::engine::terrain::haversine_distance_m(
                                src.lat, src.lon, dst.lat, dst.lon,
                            );
                            // Screen using the same bare-earth spacing and captured
                            // ITM settings as the final solve, before any LiDAR I/O.
                            let points = proto_links::profile_points(distance_m);
                            let (samples, prepared_complete) = prepared_link_profile_with_session(
                                &tm,
                                session,
                                [
                                    crate::engine::terrain::GeoPoint {
                                        lat: src.lat,
                                        lon: src.lon,
                                    },
                                    crate::engine::terrain::GeoPoint {
                                        lat: dst.lat,
                                        lon: dst.lon,
                                    },
                                ],
                                points,
                                &cancel,
                            );
                            if !prepared_complete
                                || samples.iter().any(|sample| {
                                    sample.source
                                        == crate::engine::terrain::ElevationSource::Fallback
                                        || !sample.elevation_m.is_finite()
                                })
                            {
                                planning_inputs_complete.store(false, Ordering::Relaxed);
                            }
                            if prepared_complete
                                && !proto_links::keeps_lidar_pair(
                                    &propagation,
                                    src,
                                    dst,
                                    global_freq,
                                    distance_m,
                                    &samples,
                                    snr_marginal,
                                )
                            {
                                return None;
                            }
                            // Which parts of this corridor a point cloud could
                            // still change. A long link is only possible between
                            // two sites that are already high, so most of its path
                            // is far above anything a surface can represent and
                            // the ground under it is bought for nothing. Keep
                            // the bounded clearance sampling independent of the
                            // viability screen above; it controls which spans
                            // reach point-cloud planning.
                            let clearance_points =
                                ((distance_m / 100.0).ceil() as usize).clamp(16, 400);
                            let (clearance_samples, prepared_complete) =
                                prepared_link_profile_with_session(
                                    &tm,
                                    session,
                                    [
                                        crate::engine::terrain::GeoPoint {
                                            lat: src.lat,
                                            lon: src.lon,
                                        },
                                        crate::engine::terrain::GeoPoint {
                                            lat: dst.lat,
                                            lon: dst.lon,
                                        },
                                    ],
                                    clearance_points,
                                    &cancel,
                                );
                            if !prepared_complete
                                || clearance_samples.iter().any(|sample| {
                                    sample.source
                                        == crate::engine::terrain::ElevationSource::Fallback
                                        || !sample.elevation_m.is_finite()
                                })
                            {
                                planning_inputs_complete.store(false, Ordering::Relaxed);
                            }
                            let clearance_ground: Vec<_> = clearance_samples
                                .into_iter()
                                .map(|sample| sample.elevation_m)
                                .collect();
                            let clearance_classes = if lcc.enabled {
                                lcm.generate_class_profile_cached_worker(
                                    src.lat,
                                    src.lon,
                                    dst.lat,
                                    dst.lon,
                                    clearance_ground.len(),
                                    None,
                                    0,
                                )
                            } else {
                                Vec::new()
                            };
                            if lcc.enabled && clearance_classes.contains(&0) {
                                planning_inputs_complete.store(false, Ordering::Relaxed);
                            }
                            let obstructable_spans =
                                crate::engine::itm_dsm::obstructable_corridor_spans(
                                    &crate::engine::itm_dsm::CorridorClearance {
                                        bare_profile: &clearance_ground,
                                        classes: &clearance_classes,
                                        distance_m,
                                        freq_mhz: global_freq,
                                        a_height_agl_m: src.antenna_height_agl,
                                        b_height_agl_m: dst.antenna_height_agl,
                                    },
                                );
                            Some(crate::engine::itm_dsm::PlannedLink {
                                a: crate::engine::itm_dsm::Site::new(src),
                                b: crate::engine::itm_dsm::Site::new(dst),
                                obstructable_spans,
                            })
                        },
                    );
                    let Some(planned) = planned else {
                        return;
                    };
                    corridors.extend(planned.into_iter().flatten());
                }
            }
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let sites: Vec<crate::engine::itm_dsm::Site> = nodes
                .iter()
                .filter(|node| {
                    target.as_ref().is_none_or(|t| {
                        &node.id == t
                            || corridors
                                .iter()
                                .any(|c| c.a.id == node.id || c.b.id == node.id)
                    })
                })
                .map(crate::engine::itm_dsm::Site::new)
                .collect();
            let planning_cancel = cancel.clone();
            let surface_plan = crate::engine::itm_dsm::SurfacePlan::new(
                &sites,
                &corridors,
                &lcm,
                &propagation,
                &planning_cancel,
            );
            let surface_plan = surface_plan.resolve(&planning_cancel, true);
            let plan = surface_plan.plan(&planning_cancel);
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let _ = tx.send(CalcMessage::Phases(vec![if plan_surfaces {
                PhaseUpdate::finished(CalcPhase::PlanningLinks)
            } else {
                PhaseUpdate::skipped(CalcPhase::PlanningLinks)
            }]));
            if let Some(plan) = plan {
                let estimate = crate::engine::lidar::plan::mean_cached_tile_bytes(&plan.tiles);
                *link_lidar_storage.lock().unwrap_or_else(|e| e.into_inner()) = Some(
                    crate::engine::lidar::plan::describe_lidar_storage(&plan.tiles),
                );
                wake.notify();
                let _ = tx.send(CalcMessage::Progress(
                    0,
                    total,
                    crate::engine::lidar::plan::describe_tile_plan(&plan.tiles, estimate),
                ));

                // Nodes whose ground is already held are complete before
                // the fetch even starts; the rest get a real fraction as it
                // runs, rather than an estimate extrapolated from elapsed
                // time with nothing to extrapolate from.
                let announce = |arrived: &std::collections::HashSet<String>| {
                    let stages: Vec<_> = plan.node_fractions(arrived).into_iter().collect();
                    if !stages.is_empty() {
                        let _ = tx.send(CalcMessage::NodeStages(
                            crate::node_work::NodeWorkStage::FetchingLidar,
                            stages,
                        ));
                    }
                };

                // Fetch the whole shortfall as one phase before building
                // anything. Every surface afterwards reads from disk, so a
                // run's network cost is paid here, once, against a total
                // that was known before it started.
                tx.record()
                    .set("lidar_tiles_missing", plan.tiles.missing_tiles());
                tx.record().set("lidar_prefetch_tiles_ready", 0);
                if plan.tiles.missing_tiles() > 0 {
                    // Seeded only once there is something to download. The
                    // stage draws as "Fetching LiDAR" on the map, and a
                    // fully cached plan reports every node at 1.0, so
                    // announcing it unconditionally badged every node with
                    // a completed network wait that never happened.
                    announce(&std::collections::HashSet::new());
                    let report = |progress: &crate::engine::lidar::plan::PrefetchProgress| {
                        // Includes cache hits supplied by concurrent work; this
                        // is readiness, not a count of HTTP transfers.
                        tx.record().set("lidar_prefetch_tiles_ready", progress.done);
                        tx.record()
                            .set("lidar_prefetch_tiles_unavailable", progress.failed);
                        if let Some(error) = &progress.last_error {
                            tx.record()
                                .set("lidar_prefetch_last_error", error.to_string());
                        }
                        let _ = tx.send(CalcMessage::Progress(
                            0,
                            total,
                            format!(
                                "Fetching LiDAR: {} of {} tiles ready; {} unavailable{}",
                                progress.done,
                                progress.total,
                                progress.failed,
                                progress
                                    .last_error
                                    .as_ref()
                                    .map(|error| format!(" — {}", error.reason()))
                                    .unwrap_or_default()
                            ),
                        ));
                        let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::counted(
                            CalcPhase::FetchingLidar,
                            progress.done + progress.failed,
                            progress.total,
                        )]));
                        announce(&progress.arrived);
                    };
                    let _trigger = crate::engine::download_tracker::set_download_trigger(
                        crate::engine::download_tracker::DownloadTrigger::LidarLinkCorridor,
                    );
                    match crate::engine::lidar::plan::prefetch(
                        &plan.tiles,
                        &planning_cancel,
                        report,
                    ) {
                        Ok(fetched) => {
                            tx.record().set("lidar_prefetch_tiles_ready", fetched);
                            tx.record().set(
                                "lidar_prefetch_tiles_unavailable",
                                plan.tiles.missing_tiles().saturating_sub(fetched),
                            );
                            let _ = tx.send(CalcMessage::Progress(
                                0,
                                total,
                                format!("LiDAR: {fetched} of {} tiles ready; {} unavailable; calculating", plan.tiles.missing_tiles(), plan.tiles.missing_tiles().saturating_sub(fetched)),
                            ));
                        }
                        // Offline, or the user stopped the download. The
                        // per-crop path still runs and falls back to
                        // land-cover clutter, so this reports rather than
                        // abandoning the calculation.
                        Err(error) => {
                            tx.record().set("lidar_prefetch_error", error.to_string());
                            let _ = tx.send(CalcMessage::Progress(
                                0,
                                total,
                                format!("LiDAR prefetch stopped: {error}"),
                            ));
                        }
                    }
                    // Stopped or complete, the fetch phase is over either
                    // way; the status line above says which it was.
                    let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::finished(
                        CalcPhase::FetchingLidar,
                    )]));
                } else {
                    let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::skipped(
                        CalcPhase::FetchingLidar,
                    )]));
                }

                // The fetch is the last thing this pass can say about a
                // node on its own; the solve that follows is per link. Hand
                // the badges back rather than leaving every node showing
                // the fetch's final "100%" until the run ends.
                let retired: Vec<_> = plan
                    .node_fractions(&std::collections::HashSet::new())
                    .into_keys()
                    .collect();
                if !retired.is_empty() {
                    let _ = tx.send(CalcMessage::NodesRetired(retired));
                }
            }
            // Cropping the surfaces is the longest step of a run whose tiles
            // are all cached, and it used to report nothing at all: the status
            // line kept the plan's "N of N tiles cached (100%)" and the bar sat
            // at 0% for the whole build, which reads as a hang.
            let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::started(
                CalcPhase::BuildingSurfaces,
            )]));
            let prepared =
                surface_plan.prepare_reporting(&planning_cancel, true, &mut |progress| {
                    let _ = tx.send(CalcMessage::Progress(0, total, progress.label()));
                    let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::counted(
                        CalcPhase::BuildingSurfaces,
                        progress.done,
                        progress.total,
                    )]));
                    wake.notify();
                });
            let Some(prepared) = prepared else {
                return;
            };
            let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::finished(
                CalcPhase::BuildingSurfaces,
            )]));
            surface_context = prepared;
        }

        let mut link_profiles = Vec::with_capacity(LINK_RECALCULATION_BATCH_SIZE);
        // Source changes during planning can affect pruning and frozen
        // surface selection too. Publish only a pass stable from its start;
        // a cold acquisition pass primes data for the next complete solve.
        let write_key = key_for_current_data();
        // Cleared by anything that makes this run's links depend on missing or substituted data
        // (fallback terrain, no-data land cover, non-finite results, too many links); only a
        // fully cacheable run is written to the link cache.
        let surface_evidence_complete = surface_context.persistent_cache_eligible();
        let cacheable = std::cell::Cell::new(
            resume_cache.is_none()
                && write_key.is_some()
                && write_key == initial_key
                && planning_inputs_complete.load(Ordering::Relaxed)
                && surface_evidence_complete,
        );
        let cached_links = std::cell::RefCell::new(Vec::new());
        let mut link_pairs = Vec::with_capacity(LINK_RECALCULATION_BATCH_SIZE);
        // Clutter heights and classes for each queued profile. The clutter
        // term needs the bare-earth result to compare its two routes
        // against, so it cannot be evaluated until the batch has been
        // solved.
        let mut link_clutter: Vec<(Vec<f64>, Vec<u8>)> =
            Vec::with_capacity(LINK_RECALCULATION_BATCH_SIZE);
        let mut completed = 0usize;
        let pending_rows =
            std::cell::RefCell::new(vec![Vec::<(usize, DirectedLink)>::new(); nodes.len()]);
        let evidence_complete = std::cell::RefCell::new(Vec::<bool>::new());

        let _ = tx.send(CalcMessage::Progress(
            0,
            total,
            "Preparing link terrain profiles...".to_string(),
        ));
        let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::started(
            CalcPhase::PreparingLinkProfiles,
        )]));
        wake.notify();

        // Pairs skipped by the free-space test below never reach a batch,
        // so the counter lives out here and is passed in rather than being
        // captured, keeping the two places that advance it in agreement.
        // Solves the queued profiles, keeps links at or above `snr_marginal`, and publishes
        // them. Returns `false` when the run was cancelled or the receiver is gone.
        let flush_batch = |link_profiles: &mut Vec<LinkProfile>,
                           link_pairs: &mut Vec<(usize, usize)>,
                           link_clutter: &mut Vec<(Vec<f64>, Vec<u8>)>,
                           completed: &mut usize|
         -> bool {
            if link_profiles.is_empty() {
                return true;
            }

            let results = calculate_links_parallel_with_settings(link_profiles, &propagation);
            let evaluate =
                |(batch_index, result): (usize, crate::engine::propagation::ProfileResult)| {
                    if cancel.load(Ordering::Relaxed) {
                        return (false, None);
                    }
                    let (src_index, dst_index) = link_pairs[batch_index];
                    let src = &nodes[src_index];
                    let dst = &nodes[dst_index];
                    let link_prof = &link_profiles[batch_index];
                    let mut path_loss = result.path_loss_db;

                    // One clutter term covering both routes past it. It
                    // subsumes the old terminal-only penalty, which double
                    // counted a terminal standing inside its own canopy.
                    if lcc.enabled
                        && propagation.uses_legacy_clutter_penalty()
                        && let Some((clutter, classes)) = link_clutter.get(batch_index)
                    {
                        path_loss += crate::engine::itm_dsm::clutter_excess_db_with_settings(
                            &propagation,
                            path_loss,
                            &link_prof.elevation_profile,
                            clutter,
                            classes,
                            crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
                            link_prof.tx_height_agl_m,
                            link_prof.rx_height_agl_m,
                            link_prof.step_m,
                            link_prof.freq_mhz,
                            &lcc,
                        );
                    }

                    // Each end sees the other along its own bearing, so a
                    // directional antenna contributes only the gain it has in
                    // that direction.
                    let elevation = crate::graph::models::ray_elevation_deg(
                        link_prof
                            .elevation_profile
                            .first()
                            .copied()
                            .unwrap_or(f64::NAN)
                            + link_prof.tx_height_agl_m,
                        link_prof
                            .elevation_profile
                            .last()
                            .copied()
                            .unwrap_or(f64::NAN)
                            + link_prof.rx_height_agl_m,
                        link_prof.step_m
                            * link_prof.elevation_profile.len().saturating_sub(1) as f64,
                    );
                    let rsl = src.eirp_for_ray(
                        crate::graph::models::bearing_deg(src.lat, src.lon, dst.lat, dst.lon),
                        elevation,
                    ) - path_loss
                        + dst.gain_for_ray_dbi(
                            crate::graph::models::bearing_deg(dst.lat, dst.lon, src.lat, src.lon),
                            -elevation,
                        )
                        - dst.system_loss_db;
                    let snr = rsl - dst.rx_sensitivity_dbm;

                    let finite = path_loss.is_finite() && rsl.is_finite() && snr.is_finite();
                    let link =
                        finite.then(|| {
                            (src_index, dst_index, DirectedLink {
                        source_id: src.id,
                        target_id: dst.id,
                        path_loss_db: path_loss,
                        snr_db: snr,
                        rsl_dbm: rsl,
                        receiver_noise: noise_by_node
                            .get(&dst.id)
                            .map(crate::engine::ambient_noise::NoiseFloorSelection::from),
                        provenance: crate::engine::propagation::PredictionProvenance::with_settings(
                            result.method,
                            &propagation,
                        ),
                    })
                        });
                    (finite, link)
                };
            let evaluated: Vec<_> = if crate::engine::terrain::is_main_thread() {
                results.into_iter().enumerate().map(evaluate).collect()
            } else {
                results.into_par_iter().enumerate().map(evaluate).collect()
            };
            let mut final_links = Vec::new();
            let mut records = Vec::new();
            for (batch_index, ((finite, link), &(source, destination))) in
                evaluated.into_iter().zip(link_pairs.iter()).enumerate()
            {
                if !finite {
                    cacheable.set(false);
                }
                if let Some((a, b, link)) = link {
                    let outcome = if evidence_complete.borrow()[batch_index] {
                        PairOutcome::evaluated(link.clone(), snr_marginal)
                    } else {
                        PairOutcome::Unavailable {
                            reason: UnavailableReason::IncompleteData,
                        }
                    };
                    records.push(PairRecord {
                        source: link.source_id,
                        target: link.target_id,
                        outcome,
                    });
                    if link.snr_db >= snr_marginal {
                        final_links.push((a, b, link));
                    }
                } else if !cancel.load(Ordering::Relaxed) {
                    records.push(PairRecord {
                        source: nodes[source].id,
                        target: nodes[destination].id,
                        outcome: PairOutcome::Unavailable {
                            reason: UnavailableReason::NonFiniteCalculation,
                        },
                    });
                }
            }
            if !tx.send_records(records, &cancel, &wake) {
                return false;
            }

            *completed += link_profiles.len();
            link_profiles.clear();
            evidence_complete.borrow_mut().clear();
            link_pairs.clear();
            link_clutter.clear();

            for (source, destination, link) in final_links {
                pending_rows.borrow_mut()[source].push((destination, link));
            }

            if cancel.load(Ordering::Relaxed)
                || tx
                    .send(CalcMessage::Progress(
                        *completed,
                        total,
                        propagation_status.clone(),
                    ))
                    .is_err()
                || tx
                    .send(CalcMessage::Phases(vec![PhaseUpdate::counted(
                        CalcPhase::SolvingLinks,
                        *completed,
                        total,
                    )]))
                    .is_err()
            {
                cancel.store(true, Ordering::Release);
                return false;
            }
            wake.notify();
            true
        };

        // Each physical path is prepared once in bounded parallel chunks. The
        // models still run in both directions with their own terminal context.
        // Completed reverse links wait in lightweight row buckets so publication
        // keeps the historical (source index, destination index) order.
        let mut publication_buffer = Vec::with_capacity(LINK_RECALCULATION_BATCH_SIZE);
        for (src_index, src) in nodes.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let mut candidates = Vec::new();
            for (dst_index, dst) in nodes.iter().enumerate().skip(src_index + 1) {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                if src.id == dst.id
                    || !crate::engine::link_budget::node_types_can_link(src, dst)
                    || target.is_some_and(|id| src.id != id && dst.id != id)
                {
                    continue;
                }
                for (a, b) in [(src_index, dst_index), (dst_index, src_index)] {
                    if let Some(outcome) = known(nodes[a].id, nodes[b].id) {
                        if let Some(link) =
                            outcome.link().filter(|link| link.snr_db >= snr_marginal)
                        {
                            let mut link = link.clone();
                            link.receiver_noise = noise_by_node
                                .get(&link.target_id)
                                .map(crate::engine::ambient_noise::NoiseFloorSelection::from);
                            pending_rows.borrow_mut()[a].push((b, link));
                        }
                        completed += 1;
                        tx.record().add("directed_pairs_reused", 1);
                    }
                }
                let missing: Vec<_> = [(src_index, dst_index), (dst_index, src_index)]
                    .into_iter()
                    .filter(|&(a, b)| known(nodes[a].id, nodes[b].id).is_none())
                    .collect();
                if missing.is_empty() {
                    continue;
                }
                let distance_m = crate::engine::terrain::haversine_distance_m(
                    src.lat, src.lon, dst.lat, dst.lon,
                );
                let gate = snr_marginal - FREE_SPACE_GATE_MARGIN_DB;
                let fspl_pruned = propagation.supports_optimistic_fspl_gate()
                    && free_space_link_ceiling_db(src, dst, global_freq, distance_m) < gate
                    && free_space_link_ceiling_db(dst, src, global_freq, distance_m) < gate;
                let horizon_pruned = !fspl_pruned && !proto_links.keeps_pair(src, dst, distance_m);
                if fspl_pruned || horizon_pruned {
                    completed += missing.len();
                    let reason = if fspl_pruned {
                        PruneReason::OptimisticFreeSpace
                    } else {
                        PruneReason::RadioHorizon
                    };
                    let records = missing
                        .iter()
                        .map(|&(a, b)| PairRecord {
                            source: nodes[a].id,
                            target: nodes[b].id,
                            outcome: PairOutcome::Pruned { reason },
                        })
                        .collect();
                    if !tx.send_records(records, &cancel, &wake) {
                        return;
                    }
                    if horizon_pruned {
                        tx.record().add("proto_links_pruned", 2);
                    }
                } else {
                    candidates.push((src_index, dst_index));
                }
            }
            for chunk in candidates.chunks(LINK_RECALCULATION_BATCH_SIZE / 2) {
                let paths =
                    optimization::map_profile_pairs(chunk, &tm, &cancel, |session, a, b| {
                        let src = &nodes[a];
                        let dst = &nodes[b];
                        let _context = crate::engine::download_tracker::set_download_context(
                            crate::engine::download_tracker::DownloadContext::link_corridor(
                                src, dst,
                            ),
                        );
                        let distance_m = crate::engine::terrain::haversine_distance_m(
                            src.lat, src.lon, dst.lat, dst.lon,
                        );
                        let num_pts = proto_links::profile_points(distance_m);
                        let (samples, prepared_complete) = prepared_link_profile_with_session(
                            &tm,
                            session,
                            [
                                crate::engine::terrain::GeoPoint {
                                    lat: src.lat,
                                    lon: src.lon,
                                },
                                crate::engine::terrain::GeoPoint {
                                    lat: dst.lat,
                                    lon: dst.lon,
                                },
                            ],
                            num_pts,
                            &cancel,
                        );
                        let mut complete = prepared_complete
                            && samples.iter().all(|sample| {
                                sample.source != crate::engine::terrain::ElevationSource::Fallback
                                    && sample.elevation_m.is_finite()
                            });
                        let profile: Vec<_> = samples
                            .into_iter()
                            .map(|sample| sample.elevation_m)
                            .collect();
                        let classes = if lcc.enabled {
                            lcm.generate_class_profile_cached_worker(
                                src.lat,
                                src.lon,
                                dst.lat,
                                dst.lon,
                                profile.len(),
                                None,
                                0,
                            )
                        } else {
                            vec![0; profile.len()]
                        };
                        if lcc.enabled && (classes.len() != profile.len() || classes.contains(&0)) {
                            complete = false;
                        }
                        let clutter: Vec<_> = classes
                            .iter()
                            .map(|&class| {
                                if lcc.enabled {
                                    lcc.clutter_height(class)
                                } else {
                                    0.0
                                }
                            })
                            .collect();
                        let overlays = surface_context
                            .overlays_for_path((src.lat, src.lon), (dst.lat, dst.lon));
                        let clutter = crate::engine::itm_dsm::compose_clutter_profile_with_policy(
                            &clutter,
                            &classes,
                            (src.lat, src.lon),
                            (dst.lat, dst.lon),
                            &overlays,
                            surface_context.settings().itm_dsm.ground_policy,
                        );
                        // Categorical pixels at an exact boundary and measured
                        // interval percentiles are directional. Share terrain,
                        // but preserve the original reverse raster sampling.
                        let reverse = if lcc.enabled || !overlays.is_empty() {
                            let reverse_classes = if lcc.enabled {
                                lcm.generate_class_profile_cached_worker(
                                    dst.lat,
                                    dst.lon,
                                    src.lat,
                                    src.lon,
                                    profile.len(),
                                    None,
                                    0,
                                )
                            } else {
                                vec![0; profile.len()]
                            };
                            if lcc.enabled
                                && (reverse_classes.len() != profile.len()
                                    || reverse_classes.contains(&0))
                            {
                                complete = false;
                            }
                            let categorical: Vec<_> = reverse_classes
                                .iter()
                                .map(|&class| {
                                    if lcc.enabled {
                                        lcc.clutter_height(class)
                                    } else {
                                        0.0
                                    }
                                })
                                .collect();
                            let reverse_overlays = surface_context
                                .overlays_for_path((dst.lat, dst.lon), (src.lat, src.lon));
                            let reverse_clutter =
                                crate::engine::itm_dsm::compose_clutter_profile_with_policy(
                                    &categorical,
                                    &reverse_classes,
                                    (dst.lat, dst.lon),
                                    (src.lat, src.lon),
                                    &reverse_overlays,
                                    surface_context.settings().itm_dsm.ground_policy,
                                );
                            Some(optimization::ReverseClutter {
                                clutter: reverse_clutter,
                                classes: reverse_classes,
                            })
                        } else {
                            None
                        };
                        (
                            optimization::PreparedPath {
                                terrain: profile,
                                clutter,
                                classes,
                                complete,
                                reverse,
                            },
                            distance_m,
                            prepared_complete,
                        )
                    });
                let Some(paths) = paths else {
                    return;
                };
                for (&(a, b), (path, distance_m, terrain_complete)) in chunk.iter().zip(paths) {
                    if !path.complete {
                        cacheable.set(false);
                    }
                    if !terrain_complete
                        && propagation.model
                            == crate::engine::propagation::PropagationModel::ItuRP1812Complete
                    {
                        let missing: Vec<_> = [(a, b), (b, a)]
                            .into_iter()
                            .filter(|&(source, target)| {
                                known(nodes[source].id, nodes[target].id).is_none()
                            })
                            .collect();
                        completed += missing.len();
                        let records = missing
                            .iter()
                            .map(|&(source, target)| PairRecord {
                                source: nodes[source].id,
                                target: nodes[target].id,
                                outcome: PairOutcome::Unavailable {
                                    reason: UnavailableReason::IncompleteData,
                                },
                            })
                            .collect();
                        if !tx.send_records(records, &cancel, &wake) {
                            return;
                        }
                        continue;
                    }
                    let step_m = distance_m / path.terrain.len().saturating_sub(1).max(1) as f64;
                    for (source, destination, reverse) in [(a, b, false), (b, a, true)] {
                        if known(nodes[source].id, nodes[destination].id).is_some() {
                            continue;
                        }
                        let mut job = path.direction(
                            &nodes[source],
                            &nodes[destination],
                            global_freq,
                            step_m,
                            reverse,
                        );
                        job.id = link_profiles.len();
                        let classes = path.directional_classes(reverse).into_owned();
                        let clutter = job.clutter_profile.clone().unwrap_or_default();
                        if propagation.model
                            == crate::engine::propagation::PropagationModel::ItuRP1812Complete
                            && lcc.enabled
                            && classes.contains(&0)
                        {
                            job.clutter_profile = None;
                        }
                        evidence_complete
                            .borrow_mut()
                            .push(path.complete && terrain_complete && surface_evidence_complete);
                        link_profiles.push(job);
                        link_clutter.push((clutter, classes));
                        link_pairs.push((source, destination));
                    }
                }
                if !flush_batch(
                    &mut link_profiles,
                    &mut link_pairs,
                    &mut link_clutter,
                    &mut completed,
                ) {
                    return;
                }
            }
            let mut row = std::mem::take(&mut pending_rows.borrow_mut()[src_index]);
            row.sort_unstable_by_key(|(destination, _)| *destination);
            let row: Vec<_> = row.into_iter().map(|(_, link)| link).collect();
            if cacheable.get() {
                let mut collected = cached_links.borrow_mut();
                if collected.len() + row.len() <= crate::engine::link_cache::MAX_LINKS {
                    collected.extend(row.iter().cloned());
                } else {
                    collected.clear();
                    cacheable.set(false);
                }
            }
            publication_buffer.extend(row);
            while publication_buffer.len() >= LINK_RECALCULATION_BATCH_SIZE {
                let batch = publication_buffer
                    .drain(..LINK_RECALCULATION_BATCH_SIZE)
                    .collect();
                if !tx.send_links(batch, &cancel, &wake) {
                    cancel.store(true, Ordering::Release);
                    return;
                }
            }
            if cancel.load(Ordering::Relaxed)
                || tx
                    .send(CalcMessage::Progress(
                        completed,
                        total,
                        propagation_status.clone(),
                    ))
                    .is_err()
                || tx
                    .send(CalcMessage::Phases(vec![PhaseUpdate::counted(
                        CalcPhase::SolvingLinks,
                        completed,
                        total,
                    )]))
                    .is_err()
            {
                cancel.store(true, Ordering::Release);
                return;
            }
            wake.notify();
        }

        if !tx.send_links(publication_buffer, &cancel, &wake) {
            cancel.store(true, Ordering::Release);
            return;
        }
        tx.record().set(
            "proto_link_endpoints_checked",
            proto_links.endpoints_checked(),
        );
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::finished(
            CalcPhase::PreparingLinkProfiles,
        )]));
        if !flush_batch(
            &mut link_profiles,
            &mut link_pairs,
            &mut link_clutter,
            &mut completed,
        ) {
            return;
        }
        if !cancel.load(Ordering::Relaxed) {
            if cacheable.get()
                && let (Some(cache), Some(key)) = (&cache, write_key)
            {
                cache.write_if_current(
                    key,
                    &crate::engine::link_cache::CachedLinks {
                        links: cached_links.into_inner(),
                        lidar_summary: link_lidar_storage
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone(),
                    },
                    || key_for_current_data() == Some(key),
                );
            }
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            finish(&tx);
            wake.notify();
        }
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use crate::engine::local_raster::{LocalRaster, LocalRasterSource, RasterRole};
    use crate::engine::terrain::{RasterBounds, TerrainManagerConfig, TerrainTile};

    #[test]
    fn pruning_evidence_batches_are_bounded_and_interrupted_tails_survive() {
        let (tx, rx) = std::sync::mpsc::channel();
        let sender = RecordingSender {
            inner: tx,
            pending_records: Mutex::new(Vec::new()),
            record: Mutex::new(crate::perf_log::TaskRecord::start("ledger-test")),
        };
        let cancel = AtomicBool::new(false);
        for peer in 2..=201 {
            let make = |source, target| PairRecord {
                source,
                target,
                outcome: PairOutcome::Pruned {
                    reason: PruneReason::OptimisticFreeSpace,
                },
            };
            assert!(sender.send_records(
                vec![make(1, peer), make(peer, 1)],
                &cancel,
                &Wake::noop()
            ));
        }
        // Drop mimics interruption before Finished. Its final 16 records must survive.
        drop(sender);
        let lengths: Vec<_> = rx
            .try_iter()
            .filter_map(|message| match message {
                CalcMessage::LinkCacheRecords(records) => Some(records.len()),
                _ => None,
            })
            .collect();
        assert_eq!(lengths, vec![128, 128, 128, 16]);
    }

    #[test]
    fn link_publication_chunks_preserve_order_and_precede_finished() {
        let (tx, rx) = std::sync::mpsc::channel();
        let sender = RecordingSender {
            inner: tx,
            pending_records: Mutex::new(Vec::new()),
            record: Mutex::new(crate::perf_log::TaskRecord::start("link_solve")),
        };
        let links = (0..257)
            .map(|id| DirectedLink {
                source_id: id,
                target_id: id + 1,
                path_loss_db: 100.0,
                snr_db: 20.0,
                rsl_dbm: -80.0,
                receiver_noise: None,
                provenance: Default::default(),
            })
            .collect();
        assert!(sender.send_links(links, &AtomicBool::new(false), &Wake::noop()));
        sender.send(CalcMessage::Finished).unwrap();
        let messages: Vec<_> = rx.try_iter().collect();
        let lengths: Vec<_> = messages
            .iter()
            .filter_map(|message| {
                if let CalcMessage::PartialResult(links) = message {
                    Some(links.len())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(lengths, vec![128, 128, 1]);
        let ids: Vec<_> = messages
            .iter()
            .flat_map(|message| {
                if let CalcMessage::PartialResult(links) = message {
                    links.iter().map(|link| link.source_id).collect::<Vec<_>>()
                } else {
                    Vec::new()
                }
            })
            .collect();
        assert_eq!(ids, (0..257).collect::<Vec<_>>());
        assert!(matches!(messages.last(), Some(CalcMessage::Finished)));
    }

    #[test]
    fn link_publication_stops_between_chunks_when_canceled() {
        let (tx, rx) = std::sync::mpsc::channel();
        let sender = RecordingSender {
            inner: tx,
            pending_records: Mutex::new(Vec::new()),
            record: Mutex::new(crate::perf_log::TaskRecord::start("link_solve")),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let wake_cancel = Arc::clone(&cancel);
        let wake = Wake::new(move || wake_cancel.store(true, Ordering::Release));
        let link = DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 100.0,
            snr_db: 20.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        };
        assert!(!sender.send_links(vec![link; 257], &cancel, &wake));
        let messages: Vec<_> = rx.try_iter().collect();
        assert_eq!(messages.len(), 1);
        assert!(matches!(&messages[0], CalcMessage::PartialResult(links) if links.len() == 128));
    }

    #[test]
    fn repeat_network_solve_reuses_disk_results_and_skips_expensive_phases() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let root = tempfile::tempdir().unwrap();
        let source = LocalRasterSource {
            sha256: "a".repeat(64),
            name: "Flat terrain fixture".into(),
            original_path: root.path().join("flat.tif"),
            cached_path: root.path().join("flat.tif"),
            role: RasterRole::BareEarthDem,
            bounds: RasterBounds {
                south: 47.0,
                north: 48.0,
                west: -123.0,
                east: -122.0,
            },
            width: 2,
            height: 2,
            vertical_units: "m".into(),
            vertical_datum: "fixture".into(),
            vertical_offset_m: 0.0,
            enabled: true,
        };
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(root.path().join("terrain")),
            TerrainManagerConfig {
                local_dem_sources: vec![source.clone()],
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        ));
        terrain
            .local_source_store()
            .insert(LocalRaster {
                tile: Arc::new(TerrainTile {
                    bounds: source.bounds,
                    width: 2,
                    height: 2,
                    storage: crate::engine::terrain::TerrainStorage::Dense(vec![100.0; 4]),
                }),
                source,
            })
            .unwrap();
        let land_cover = Arc::new(LandCoverManager::new(Some(root.path().join("landcover"))));
        let population = Arc::new(PopulationManager::with_sources(
            Some(root.path().join("population")),
            Vec::new(),
        ));
        let mut a = crate::graph::models::NodeProfile::default().resolve(None);
        a.id = 1;
        a.lat = 47.5;
        a.lon = -122.5;
        a.node_type = crate::graph::models::NodeType::Repeater;
        let mut b = a.clone();
        b.id = 2;
        b.lon += 0.001;
        let solve = |nodes: Vec<ResolvedNodeProfile>, cutoff| {
            let (sender, receiver) = std::sync::mpsc::channel();
            LinkSolve {
                cache: Some(Arc::new(crate::engine::link_cache::LinkCache::new(
                    root.path(),
                ))),
                nodes,
                target: None,
                frequency_mhz: 915.0,
                snr_marginal_db: cutoff,
                ambient_noise: Default::default(),
                propagation: Default::default(),
                land_cover_config: LandCoverConfig {
                    enabled: false,
                    ..Default::default()
                },
                terrain: terrain.clone(),
                land_cover: land_cover.clone(),
                population: population.clone(),
                lidar_storage: Default::default(),
                population_data_revision: 0,
                propagation_status: "fixture solve".into(),
                cancel: None,
                saved_links: None,
            }
            .run(sender, Wake::noop());
            receiver.try_iter().collect::<Vec<_>>()
        };
        let first = solve(vec![a.clone(), b.clone()], -1000.0);
        let second = solve(vec![a.clone(), b.clone()], -1000.0);
        let links = |messages: &[CalcMessage]| {
            messages
                .iter()
                .flat_map(|message| match message {
                    CalcMessage::PartialResult(links) => links
                        .iter()
                        .map(|link| {
                            (
                                link.source_id,
                                link.target_id,
                                link.path_loss_db.to_bits(),
                                link.snr_db.to_bits(),
                            )
                        })
                        .collect(),
                    _ => Vec::new(),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(links(&first).len(), 2);
        assert_eq!(links(&first), links(&second));
        assert!(
            second
                .iter()
                .any(|message| matches!(message, CalcMessage::Finished))
        );
        assert!(second.iter().any(|message| matches!(message, CalcMessage::Progress(_, _, status) if status.contains("cached network links"))), "repeat solve must use its persisted result");
        assert!(!second.iter().any(|message| matches!(message, CalcMessage::Progress(_, _, status) if status == "Preparing link terrain profiles...")));
        let changed = solve(vec![a.clone(), b.clone()], 1000.0);
        assert!(links(&changed).is_empty());
        assert!(!changed.iter().any(|message| matches!(message, CalcMessage::Progress(_, _, status) if status.contains("cached network links"))), "a changed cutoff must miss");
        let empty_hit = solve(vec![a.clone(), b.clone()], 1000.0);
        assert!(links(&empty_hit).is_empty());
        assert!(empty_hit.iter().any(|message| matches!(message, CalcMessage::Progress(_, _, status) if status.contains("cached network links"))));

        // A marker never links, so its pairs must not count toward progress either: the run
        // has to report done == total at the end.
        let mut marker = a.clone();
        marker.id = 3;
        marker.lat += 0.001;
        marker.node_type = crate::graph::models::NodeType::Marker;
        let with_marker = solve(vec![a.clone(), b.clone(), marker], -1000.0);
        let last_progress = with_marker
            .iter()
            .filter_map(|message| match message {
                CalcMessage::Progress(done, total, _) => Some((*done, *total)),
                _ => None,
            })
            .next_back()
            .expect("progress reported");
        assert_eq!(last_progress, (2, 2));

        // Thirteen radios produce 156 directed links: enough to cross a publication boundary
        // both when solving cold and when replaying the resulting cache entry.
        let many: Vec<_> = (1..=13)
            .map(|id| {
                let mut node = a.clone();
                node.id = id;
                node.lon += f64::from(id) * 0.0001;
                node
            })
            .collect();
        let cold = solve(many.clone(), -1000.0);
        let cached = solve(many, -1000.0);
        assert!(
            cold.iter().any(|message| matches!(message,
            CalcMessage::Progress(_, _, status) if status == "Preparing link terrain profiles..."))
        );
        assert!(cached.iter().any(|message| matches!(message,
            CalcMessage::Progress(_, _, status) if status.contains("cached network links"))));
        assert_eq!(links(&cold).len(), 156);
        assert_eq!(links(&cold), links(&cached));
        for messages in [&cold, &cached] {
            let chunk_lengths: Vec<_> = messages
                .iter()
                .filter_map(|message| match message {
                    CalcMessage::PartialResult(links) => Some(links.len()),
                    _ => None,
                })
                .collect();
            assert_eq!(chunk_lengths, vec![128, 28]);
            assert!(matches!(messages.last(), Some(CalcMessage::Finished)));
        }

        // Keep the configured source ID, replace its actual immutable payload.
        // Persistent identity must follow data, not session load counters.
        let registered = terrain.config().local_dem_sources[0].clone();
        terrain
            .local_source_store()
            .insert(LocalRaster {
                tile: Arc::new(TerrainTile {
                    bounds: registered.bounds,
                    width: 2,
                    height: 2,
                    storage: crate::engine::terrain::TerrainStorage::Dense(vec![200.0; 4]),
                }),
                source: registered,
            })
            .unwrap();
        let replaced = solve(vec![a.clone(), b.clone()], -1000.0);
        assert!(!replaced.iter().any(|message| matches!(message, CalcMessage::Progress(_, _, status) if status.contains("cached network links"))));
        terrain.local_source_store().replace(Vec::new()).unwrap();
        for _ in 0..2 {
            let unavailable = solve(vec![a.clone(), b.clone()], -1000.0);
            assert!(!unavailable.iter().any(|message| matches!(message, CalcMessage::Progress(_, _, status) if status.contains("cached network links"))), "unavailable registered terrain must never be persisted as a fallback solve");
        }
    }

    #[test]
    fn opened_network_reuses_links_saved_for_the_same_inputs() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let root = tempfile::tempdir().unwrap();
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(root.path().join("terrain")),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        ));
        let land_cover = Arc::new(LandCoverManager::new(Some(root.path().join("landcover"))));
        let population = Arc::new(PopulationManager::with_sources(
            Some(root.path().join("population")),
            Vec::new(),
        ));
        let mut a = crate::graph::models::NodeProfile::default().resolve(None);
        a.id = 1;
        a.lat = 47.5;
        a.lon = -122.5;
        a.node_type = crate::graph::models::NodeType::Repeater;
        let mut b = a.clone();
        b.id = 2;
        b.lon += 0.001;
        let solve = |saved_links: Option<SavedLinks>| {
            let (sender, receiver) = std::sync::mpsc::channel();
            LinkSolve {
                cache: None,
                nodes: vec![a.clone(), b.clone()],
                target: None,
                frequency_mhz: 915.0,
                snr_marginal_db: -1000.0,
                ambient_noise: Default::default(),
                propagation: Default::default(),
                land_cover_config: LandCoverConfig {
                    enabled: false,
                    ..Default::default()
                },
                terrain: terrain.clone(),
                land_cover: land_cover.clone(),
                population: population.clone(),
                lidar_storage: Default::default(),
                population_data_revision: 0,
                propagation_status: "fixture solve".into(),
                cancel: None,
                saved_links,
            }
            .run(sender, Wake::noop());
            receiver.try_iter().collect::<Vec<_>>()
        };
        let inputs_of = |messages: &[CalcMessage]| {
            messages.iter().find_map(|message| match message {
                CalcMessage::LinkInputs(inputs) => Some(inputs.clone()),
                _ => None,
            })
        };
        let reused = |messages: &[CalcMessage]| {
            messages.iter().any(|message| {
                matches!(message, CalcMessage::Progress(_, _, status) if status == "Reused links saved with this network")
            })
        };
        let inputs = inputs_of(&solve(None)).expect("a finished run names its inputs");
        let saved = DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 100.0,
            snr_db: 12.5,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        };

        let opened = solve(Some(SavedLinks {
            inputs: inputs.clone(),
            links: vec![saved.clone()],
            cache: None,
        }));
        assert!(reused(&opened));
        let published: Vec<_> = opened
            .iter()
            .flat_map(|message| match message {
                CalcMessage::PartialResult(links) => links.clone(),
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].snr_db, saved.snr_db);
        assert!(
            published[0].receiver_noise.is_some(),
            "noise floors are sampled fresh"
        );
        assert_eq!(
            inputs_of(&opened),
            Some(inputs.clone()),
            "reused links stay current"
        );

        let cached_record = PairRecord {
            source: 1,
            target: 2,
            outcome: PairOutcome::evaluated(saved.clone(), -1000.0),
        };
        let mut partial = NetworkLinkCache::new(inputs.clone(), -1000.0);
        partial.append(vec![cached_record]);
        assert!(
            partial.get(2, 1).is_none(),
            "the reverse direction is unknown, not a failed link"
        );
        let resumed = solve(Some(SavedLinks {
            inputs: inputs.clone(),
            links: Vec::new(),
            cache: Some(partial.clone()),
        }));
        let result_records: Vec<_> = resumed
            .iter()
            .flat_map(|message| match message {
                CalcMessage::LinkCacheRecords(records) => records.clone(),
                _ => Vec::new(),
            })
            .collect();
        assert!(
            result_records
                .iter()
                .all(|record| record.source == 2 && record.target == 1),
            "resume must only evaluate the missing direction"
        );
        assert_eq!(result_records.len(), 1);
        assert!(resumed.iter().any(|message|matches!(message,CalcMessage::PartialResult(links) if links.iter().any(|link|link.source_id==1 && link.target_id==2 && link.snr_db==12.5))));
        partial.append(vec![PairRecord {
            source: 2,
            target: 1,
            outcome: PairOutcome::evaluated(
                DirectedLink {
                    source_id: 2,
                    target_id: 1,
                    snr_db: -1001.0,
                    ..saved.clone()
                },
                -1000.0,
            ),
        }]);
        let complete = solve(Some(SavedLinks {
            inputs: inputs.clone(),
            links: Vec::new(),
            cache: Some(partial),
        }));
        assert!(
            !complete
                .iter()
                .any(|message| matches!(message, CalcMessage::LinkCacheRecords(_))),
            "known below-margin evidence is reusable and must not be re-evaluated"
        );
        assert!(complete.iter().any(|message|matches!(message,CalcMessage::PartialResult(links) if links.len()==1 && links[0].source_id==1)));
        assert!(matches!(complete.last(), Some(CalcMessage::Finished)));
        let mut pruned = NetworkLinkCache::new(inputs.clone(), -1000.0);
        pruned.append(vec![
            PairRecord {
                source: 1,
                target: 2,
                outcome: PairOutcome::Pruned {
                    reason: PruneReason::RadioHorizon,
                },
            },
            PairRecord {
                source: 2,
                target: 1,
                outcome: PairOutcome::Pruned {
                    reason: PruneReason::RadioHorizon,
                },
            },
        ]);
        let resumed_pruned = solve(Some(SavedLinks {
            inputs: inputs.clone(),
            links: Vec::new(),
            cache: Some(pruned.clone()),
        }));
        assert!(!resumed_pruned.iter().any(|message| matches!(
            message,
            CalcMessage::PartialResult(_) | CalcMessage::LinkCacheRecords(_)
        )));
        assert!(matches!(resumed_pruned.last(), Some(CalcMessage::Finished)));
        let invalidated = solve(Some(SavedLinks {
            inputs: "d".repeat(64),
            links: Vec::new(),
            cache: Some(pruned),
        }));
        assert!(invalidated.iter().any(|message|matches!(message,CalcMessage::LinkCacheRecords(records) if !records.is_empty())),"changed inputs must start new evidence");

        let edited = solve(Some(SavedLinks {
            inputs: "links saved before an edit".into(),
            links: vec![saved],
            cache: None,
        }));
        assert!(!reused(&edited));
        assert!(inputs_of(&edited).is_some());
    }
}
